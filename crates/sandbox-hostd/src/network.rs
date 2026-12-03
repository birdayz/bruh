//! `NETWORK_MODE_FULL`: outbound IPv4 through NAT on a host-private bridge.
//!
//! Each FULL incarnation gets a network namespace `bruh-sb-<incarnation>` and a
//! veth pair: the host end `bsbh<10 hex>` (derived from the incarnation) is an
//! isolated port of the bridge, the guest end is `eth0` in the namespace with
//! an address from the subnet and a default route via the bridge's address.
//! runsc runs with `--network=sandbox` inside that namespace: gVisor's own
//! network stack takes over `eth0`; the host kernel only bridges and routes.
//!
//! The firewall, `inet bruh_sandbox` and `bridge bruh_sandbox`, replaced
//! atomically together (README "Networking" has the contract):
//!
//! - **Layer 2.** Every port is pinned to its sandbox's MAC (derived from the
//!   incarnation, set on the guest's `eth0`) and leased address: MAC learning
//!   and unknown-unicast flooding are off, a static FDB entry and a permanent
//!   neighbour entry name the pair, and the bridge-family table drops any frame
//!   from a port that is not IPv4 or ARP carrying exactly that MAC and address.
//!   Ports are isolated from each other. A Docker sandbox, which may craft raw
//!   frames, cannot take another sandbox's MAC, address or traffic.
//! - **Host.** Bridge traffic to any host-local address is dropped at
//!   `prerouting`, before NAT, so ports another ruleset DNATs (Docker `-p`) are
//!   unreachable too; what reaches `input` from the bridge is dropped.
//! - **Egress.** Forwarded traffic from the bridge may leave only through the
//!   host's uplinks, the interfaces it routes the internet through when the
//!   firewall was last asserted: those of the main table's IPv4 default
//!   routes (every nexthop) and those the kernel's forwarding lookup picks for
//!   a sandbox's traffic to the internet (policy routing and a VPN's
//!   `0/1`/`128/1` routes, see [`INTERNET`]). Other local networks (Docker
//!   and other bridges, Tailscale peers) and other sandboxes are not
//!   reachable. IPv6 is dropped. Connections into the bridge are dropped
//!   except replies, and egress is masqueraded.
//! - **DNS.** A sandbox gets only resolvers it can reach: the forwarding
//!   lookup from its address must leave through an uplink (not a host
//!   address, not another local network).
//! - **Other rulesets.** Every nftables base chain is evaluated, so a drop
//!   policy elsewhere (Docker's and Tailscale's iptables `FORWARD`) would still
//!   drop the bridge's egress; the dedicated chain `BRUH-SANDBOX-FORWARD`,
//!   jumped to from `FORWARD` and written with iptables-nft, accepts exactly
//!   that egress (bridge to an uplink) and its replies, nothing else. No rule
//!   of another table is changed.
//!
//! Every firewall write (the periodic check, an attach, a detach) is
//! serialized by one lock, so a rewrite, which replaces the port set from the
//! in-memory state, never commits a stale set after an attach added its port.
//!
//! Every name this module creates is derived from an incarnation and checked
//! before anything is deleted; the sweep never touches a namespace or link
//! that does not carry one of these exact shapes.

use crate::error::{Code, fault};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

pub const TABLE: &str = "bruh_sandbox";
pub const FORWARD_CHAIN: &str = "BRUH-SANDBOX-FORWARD";
const NETNS_DIR: &str = "/run/netns";
const NETNS_PREFIX: &str = "bruh-sb-";
const VETH_PREFIX: &str = "bsbh";
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const IP: &str = "/usr/bin/ip";
const NFT: &str = "/usr/bin/nft";
const IPTABLES: &str = "/usr/bin/iptables";
const IPTABLES_RESTORE: &str = "/usr/bin/iptables-restore";
const RESOLVED: &str = "/run/systemd/resolve/resolv.conf";
const RESOLV: &str = "/etc/resolv.conf";
const MAX_NAMESERVERS: usize = 3;
const BRIDGE_TOOL: &str = "/usr/bin/bridge";
/// Where "the internet" is routed, asked of the kernel's forwarding lookup
/// (no packet is sent): one public address in each half of the IPv4 space,
/// since a VPN may route `0.0.0.0/1` and `128.0.0.0/1` instead of a default.
pub const INTERNET: [Ipv4Addr; 2] = [Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(149, 112, 112, 112)];

type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = Result<T>> + Send + 'a>>;

/// How [`Network`] runs host networking tools: [`System`] runs them, tests
/// substitute a fake that models them.
pub trait Runner: Send + Sync + 'static {
    fn run<'a>(
        &'a self,
        program: &'a str,
        args: &'a [&'a str],
        stdin: Option<&'a [u8]>,
    ) -> BoxFuture<'a, Vec<u8>>;
}

/// The host's tools, through [`run`].
pub struct System;

impl Runner for System {
    fn run<'a>(
        &'a self,
        program: &'a str,
        args: &'a [&'a str],
        stdin: Option<&'a [u8]>,
    ) -> BoxFuture<'a, Vec<u8>> {
        Box::pin(run(program, args, stdin))
    }
}

fn subnet() -> String {
    "10.88.0.0/16".into()
}
fn bridge() -> String {
    "bruh-sb0".into()
}

/// The host config's `network` object.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkConfig {
    /// Offer NETWORK_MODE_FULL. It changes the host's firewall.
    #[serde(default)]
    pub full: bool,
    #[serde(default = "subnet")]
    pub subnet: String,
    #[serde(default = "bridge")]
    pub bridge: String,
    /// Upstream DNS servers; empty: the host's (systemd-resolved's upstream
    /// list, else /etc/resolv.conf), never a loopback stub.
    #[serde(default)]
    pub dns: Vec<String>,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            full: false,
            subnet: subnet(),
            bridge: bridge(),
            dns: Vec::new(),
        }
    }
}

impl NetworkConfig {
    pub fn validate(&self) -> Result<()> {
        validate_link_name(&self.bridge)?;
        ensure!(
            !self.bridge.starts_with(VETH_PREFIX),
            "network.bridge must not start with {VETH_PREFIX}"
        );
        let subnet: Subnet = self.subnet.parse()?;
        ensure!(subnet.size() >= 4, "network.subnet is too small");
        ensure!(
            self.dns.len() <= MAX_NAMESERVERS,
            "at most {MAX_NAMESERVERS} DNS servers"
        );
        for server in &self.dns {
            let address: Ipv4Addr = server
                .parse()
                .with_context(|| format!("network.dns {server:?} is not an IPv4 address"))?;
            ensure!(
                !address.is_loopback() && !address.is_unspecified(),
                "network.dns {server} is not usable from a sandbox"
            );
        }
        Ok(())
    }

    pub fn subnet(&self) -> Result<Subnet> {
        self.subnet.parse()
    }
}

/// A name the kernel gave an uplink that is safe in an nft quoted string and
/// as an iptables argument: VLANs (`eth0.100`) and the like, but no
/// wildcard (`*`, `+`), quote, space or leading `-`.
fn uplink_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 15
        && !name.starts_with(['-', '.'])
        && !name.starts_with(VETH_PREFIX)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn validate_link_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 15
            && !name.starts_with('-')
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "invalid network interface name {name:?}"
    );
    Ok(())
}

/// An IPv4 network: the first host address is the bridge's, the rest are
/// allocated to incarnations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Subnet {
    network: u32,
    prefix: u8,
}

impl std::str::FromStr for Subnet {
    type Err = anyhow::Error;
    fn from_str(value: &str) -> Result<Self> {
        let (address, prefix) = value
            .split_once('/')
            .with_context(|| format!("subnet {value:?} needs a /prefix"))?;
        let address: Ipv4Addr = address
            .parse()
            .with_context(|| format!("invalid subnet {value:?}"))?;
        let prefix: u8 = prefix
            .parse()
            .with_context(|| format!("invalid subnet {value:?}"))?;
        ensure!((8..=30).contains(&prefix), "subnet prefix must be /8../30");
        let network = u32::from(address);
        let mask = u32::MAX << (32 - prefix);
        ensure!(network & !mask == 0, "subnet {value} has host bits set");
        // Both ends: 192.168.0.0/15 starts private but covers public space.
        let last = Ipv4Addr::from(network | !mask);
        ensure!(
            address.is_private() && last.is_private(),
            "subnet {value} must lie within one RFC 1918 block"
        );
        Ok(Self { network, prefix })
    }
}

impl std::fmt::Display for Subnet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", Ipv4Addr::from(self.network), self.prefix)
    }
}

impl Subnet {
    fn size(&self) -> u64 {
        1u64 << (32 - self.prefix)
    }
    pub fn prefix(&self) -> u8 {
        self.prefix
    }
    pub fn gateway(&self) -> Ipv4Addr {
        Ipv4Addr::from(self.network + 1)
    }
    pub fn contains(&self, address: Ipv4Addr) -> bool {
        let mask = u32::MAX << (32 - self.prefix);
        u32::from(address) & mask == self.network
    }
    /// The lowest address not in `used`, excluding network, gateway and
    /// broadcast.
    pub fn allocate(&self, used: &HashSet<Ipv4Addr>) -> Option<Ipv4Addr> {
        let last = self.network as u64 + self.size() - 1;
        (self.network as u64 + 2..last)
            .map(|a| Ipv4Addr::from(a as u32))
            .find(|a| !used.contains(a))
    }
}

/// The namespace of an incarnation.
pub fn netns_name(incarnation: &str) -> String {
    format!("{NETNS_PREFIX}{incarnation}")
}

pub fn netns_path(incarnation: &str) -> PathBuf {
    Path::new(NETNS_DIR).join(netns_name(incarnation))
}

/// The host end of an incarnation's veth pair: 14 characters, within IFNAMSIZ.
pub fn veth_name(incarnation: &str) -> String {
    let hash = Sha256::digest(format!("bruh-sandbox-veth\0{incarnation}").as_bytes());
    let hex: String = hash.iter().take(5).map(|b| format!("{b:02x}")).collect();
    format!("{VETH_PREFIX}{hex}")
}

/// The incarnation a namespace name belongs to, if it is one of ours.
pub fn netns_incarnation(name: &str) -> Option<&str> {
    let id = name.strip_prefix(NETNS_PREFIX)?;
    let parsed = uuid::Uuid::parse_str(id).ok()?;
    (parsed.hyphenated().to_string() == id).then_some(id)
}

fn is_veth_name(name: &str) -> bool {
    name.strip_prefix(VETH_PREFIX).is_some_and(|hex| {
        hex.len() == 10
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// One sandbox's bridge port: the only MAC and address its frames may carry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Port {
    pub veth: String,
    pub mac: String,
    pub address: Ipv4Addr,
}

impl Port {
    fn element(&self) -> String {
        format!("\"{}\" . {} . {}", self.veth, self.mac, self.address)
    }
}

/// The guest's MAC: locally administered unicast, derived from the
/// incarnation.
pub fn mac_for(incarnation: &str) -> String {
    let hash = Sha256::digest(format!("bruh-sandbox-mac\0{incarnation}").as_bytes());
    let mut bytes = [0u8; 6];
    bytes[0] = 0x02;
    bytes[1..].copy_from_slice(&hash[..5]);
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn uplink_set(uplinks: &[String]) -> String {
    let names: Vec<String> = uplinks.iter().map(|u| format!("\"{u}\"")).collect();
    format!("{{ {} }}", names.join(", "))
}

/// Both tables, replacing any previous versions atomically. `uplinks` are the
/// interfaces egress may use; `ports` the attached sandboxes.
pub fn ruleset(bridge: &str, subnet: Subnet, uplinks: &[String], ports: &[Port]) -> String {
    let egress = if uplinks.is_empty() {
        // No default route: nothing to forward to.
        format!("iifname \"{bridge}\" drop")
    } else {
        format!(
            "iifname \"{bridge}\" oifname != {} drop",
            uplink_set(uplinks)
        )
    };
    let masquerade = if uplinks.is_empty() {
        String::new()
    } else {
        format!(
            "ip saddr {subnet} oifname {} masquerade",
            uplink_set(uplinks)
        )
    };
    let elements = if ports.is_empty() {
        String::new()
    } else {
        let list: Vec<String> = ports.iter().map(Port::element).collect();
        format!("\n\t\telements = {{ {} }}", list.join(", "))
    };
    let veths = format!("{VETH_PREFIX}*");
    format!(
        r#"add table inet {TABLE}
delete table inet {TABLE}
add table bridge {TABLE}
delete table bridge {TABLE}
table inet {TABLE} {{
	chain prerouting {{
		type filter hook prerouting priority raw; policy accept;
		iifname "{bridge}" fib daddr type local drop
	}}
	chain input {{
		type filter hook input priority filter; policy accept;
		iifname "{bridge}" drop
	}}
	chain forward {{
		type filter hook forward priority filter; policy accept;
		iifname "{bridge}" meta nfproto ipv6 drop
		iifname "{bridge}" ip saddr != {subnet} drop
		{egress}
		oifname "{bridge}" ct state established,related accept
		oifname "{bridge}" drop
	}}
	chain output {{
		type filter hook output priority filter; policy accept;
		oifname "{bridge}" ct state established,related accept
		oifname "{bridge}" drop
	}}
	chain postrouting {{
		type nat hook postrouting priority srcnat; policy accept;
		{masquerade}
	}}
}}
table bridge {TABLE} {{
	set ports {{
		type ifname . ether_addr . ipv4_addr{elements}
	}}
	chain prerouting {{
		type filter hook prerouting priority filter; policy accept;
		iifname "{veths}" ether type != {{ ip, arp }} drop
		iifname "{veths}" ether type ip iifname . ether saddr . ip saddr != @ports drop
		iifname "{veths}" ether type arp iifname . ether saddr . arp saddr ip != @ports drop
		iifname "{veths}" ether type arp iifname . arp saddr ether . arp saddr ip != @ports drop
	}}
}}
"#
    )
}

/// The `iptables-restore --noflush` input that (re)writes the dedicated
/// FORWARD chain: the bridge's egress through an uplink and its replies.
/// Declaring a user chain flushes it; `jump` adds the jump from FORWARD (only
/// when it is missing, so it is never duplicated).
pub fn forward_rules(bridge: &str, uplinks: &[String], jump: bool) -> String {
    let mut rules = format!("*filter\n:{FORWARD_CHAIN} - [0:0]\n");
    for uplink in uplinks {
        rules.push_str(&format!(
            "-A {FORWARD_CHAIN} -i {bridge} -o {uplink} -j ACCEPT\n"
        ));
    }
    rules.push_str(&format!(
        "-A {FORWARD_CHAIN} -o {bridge} -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT\n"
    ));
    if jump {
        rules.push_str(&format!("-I FORWARD 1 -j {FORWARD_CHAIN}\n"));
    }
    rules.push_str("COMMIT\n");
    rules
}

/// The interfaces of the main table's IPv4 default routes, from
/// `ip -j -4 route show default`: each route's `dev`, or every nexthop's for a
/// multipath route.
pub fn parse_uplinks(json: &[u8], bridge: &str) -> Result<Vec<String>> {
    let routes: serde_json::Value = serde_json::from_slice(json).context("decode ip route")?;
    let mut uplinks: Vec<String> = routes
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|route| {
            let nexthops = route["nexthops"].as_array().into_iter().flatten();
            std::iter::once(&route["dev"]).chain(nexthops.map(|hop| &hop["dev"]))
        })
        .filter_map(serde_json::Value::as_str)
        .filter(|dev| *dev != bridge && uplink_name_ok(dev))
        .map(str::to_owned)
        .collect();
    uplinks.sort();
    uplinks.dedup();
    Ok(uplinks)
}

/// Where the kernel forwards a sandbox's packet, from `ip -j -4 route get
/// DESTINATION from SANDBOX iif BRIDGE`: the output interface, or `None` for a
/// host-local destination (`type local`) or any other non-unicast route.
pub fn forwarded_device(json: &[u8]) -> Option<String> {
    let routes: serde_json::Value = serde_json::from_slice(json).ok()?;
    let route = routes.get(0)?;
    if route
        .get("type")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|kind| kind != "unicast")
    {
        return None;
    }
    route["dev"].as_str().map(str::to_owned)
}

/// Usable upstream servers from a resolv.conf: IPv4, not loopback.
pub fn upstream_servers(contents: &str) -> Vec<Ipv4Addr> {
    contents
        .lines()
        .filter_map(|line| line.split('#').next()?.trim().strip_prefix("nameserver"))
        .filter_map(|rest| rest.trim().parse::<Ipv4Addr>().ok())
        .filter(|a| !a.is_loopback() && !a.is_unspecified())
        .take(MAX_NAMESERVERS)
        .collect()
}

pub fn resolv_conf(servers: &[Ipv4Addr]) -> String {
    let mut out = String::from("# Written by bruh-sandbox-hostd for this incarnation.\n");
    for server in servers {
        out.push_str(&format!("nameserver {server}\n"));
    }
    out
}

/// A FULL incarnation's address, in the catalog (kind `leases`, keyed by
/// incarnation) from before its namespace exists until it is torn down.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lease {
    pub incarnation: String,
    pub sandbox: String,
    pub address: Ipv4Addr,
}

/// How an incarnation's bridge port reaches its guest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Link {
    /// A veth pair whose guest end is `eth0` in the incarnation's own
    /// namespace, configured here (runsc).
    #[default]
    Veth,
    /// A persistent tap that the VMM, running as `uid`/`gid` without
    /// capabilities, opens; the guest configures its own address
    /// (Firecracker). No namespace.
    Tap { uid: u32, gid: u32 },
}

/// What a runtime needs for a FULL incarnation.
#[derive(Clone, Debug)]
pub struct Attachment {
    /// The namespace runsc joins; empty for a tap.
    pub netns: PathBuf,
    pub resolv_conf: String,
    /// The host end: the veth or tap on the bridge.
    pub port: String,
    pub tap: bool,
    /// The only MAC and address the port passes.
    pub mac: String,
    pub address: Ipv4Addr,
    pub prefix: u8,
    pub gateway: Ipv4Addr,
}

/// Host-side FULL networking. Present only when the config enables it.
pub struct Network {
    config: NetworkConfig,
    subnet: Subnet,
    runner: Box<dyn Runner>,
    /// The resolv.conf files read for the host's upstream servers, in order.
    resolv: Vec<PathBuf>,
    /// Held across every firewall write and port change (module doc).
    firewall: tokio::sync::Mutex<()>,
    state: std::sync::Mutex<State>,
}

#[derive(Default)]
struct State {
    /// What the firewall was last written for and how it then listed, to
    /// re-assert it cheaply: rewrite only when a listing or the uplinks
    /// changed.
    written: Option<Written>,
    /// Attached sandboxes, by incarnation.
    ports: std::collections::BTreeMap<String, Port>,
}

#[derive(Clone, PartialEq, Eq)]
struct Written {
    listings: Listings,
    uplinks: Vec<String>,
}

type Listings = (Vec<u8>, Vec<u8>, Vec<u8>);

impl Network {
    pub fn new(config: NetworkConfig) -> Result<Self> {
        for tool in [IP, NFT, IPTABLES, IPTABLES_RESTORE, BRIDGE_TOOL] {
            trusted_tool(Path::new(tool))?;
        }
        Self::with_runner(
            config,
            Box::new(System),
            vec![RESOLVED.into(), RESOLV.into()],
        )
    }

    /// With another way to run the tools and other resolv.conf files: tests.
    pub fn with_runner(
        config: NetworkConfig,
        runner: Box<dyn Runner>,
        resolv: Vec<PathBuf>,
    ) -> Result<Self> {
        config.validate()?;
        let subnet = config.subnet()?;
        Ok(Self {
            config,
            subnet,
            runner,
            resolv,
            firewall: tokio::sync::Mutex::default(),
            state: std::sync::Mutex::default(),
        })
    }

    pub fn subnet(&self) -> Subnet {
        self.subnet
    }

    async fn run(&self, program: &str, args: &[&str], stdin: Option<&[u8]>) -> Result<Vec<u8>> {
        self.runner.run(program, args, stdin).await
    }

    /// Create or adopt the bridge, require IPv4 forwarding, write the firewall.
    pub async fn prepare(&self) -> Result<()> {
        let bridge = &self.config.bridge;
        let links: serde_json::Value =
            serde_json::from_slice(&self.run(IP, &["-j", "-d", "addr", "show"], None).await?)
                .context("decode ip addr")?;
        let links = links.as_array().context("ip addr is not a list")?;
        let mut ours = None;
        for link in links {
            let name = link["ifname"].as_str().unwrap_or_default();
            for address in link["addr_info"].as_array().into_iter().flatten() {
                if address["family"] != "inet" {
                    continue;
                }
                let Some(local) = address["local"]
                    .as_str()
                    .and_then(|a| a.parse::<Ipv4Addr>().ok())
                else {
                    continue;
                };
                ensure!(
                    name == bridge || !self.subnet.contains(local),
                    "network.subnet {} overlaps {local} on {name}",
                    self.subnet
                );
            }
            if name == bridge {
                ours = Some(link);
            }
        }
        match ours {
            Some(link) => ensure!(
                link["linkinfo"]["info_kind"] == "bridge",
                "{bridge} exists and is not a bridge"
            ),
            None => {
                self.run(IP, &["link", "add", bridge, "type", "bridge"], None)
                    .await?;
            }
        }
        let gateway = format!("{}/{}", self.subnet.gateway(), self.subnet.prefix());
        // `replace` is idempotent for our own address.
        self.run(IP, &["addr", "replace", &gateway, "dev", bridge], None)
            .await?;
        let _ = std::fs::write(
            format!("/proc/sys/net/ipv6/conf/{bridge}/disable_ipv6"),
            "1",
        );
        self.run(IP, &["link", "set", bridge, "up"], None).await?;
        let forwarding =
            std::fs::read_to_string("/proc/sys/net/ipv4/ip_forward").context("read ip_forward")?;
        if forwarding.trim() != "1" {
            std::fs::write("/proc/sys/net/ipv4/ip_forward", "1").context("enable ip_forward")?;
            eprintln!(
                "enabled net.ipv4.ip_forward: a host-wide change, required for NETWORK_MODE_FULL"
            );
        }
        self.assert_firewall().await
    }

    /// Make sure the firewall is as written for the current uplinks: list our
    /// tables and chain, and the FORWARD jump, and rewrite everything if any
    /// of them changed or vanished (another tool flushed the ruleset, Docker
    /// rebuilt FORWARD) or the uplinks moved.
    pub async fn assert_firewall(&self) -> Result<()> {
        let _firewall = self.firewall.lock().await;
        self.assert_locked().await.map(drop)
    }

    /// `assert_firewall` under the firewall lock; the uplinks it holds for.
    async fn assert_locked(&self) -> Result<Vec<String>> {
        // Concurrently: every FULL launch waits for this.
        let (uplinks, listings, jumped) =
            tokio::join!(self.uplinks(), self.listings(), self.jumped());
        let uplinks = uplinks?;
        let written = self.state.lock().unwrap().written.clone();
        if let Some(written) = &written
            && written.uplinks == uplinks
            && listings.ok().as_ref() == Some(&written.listings)
            && jumped
        {
            return Ok(uplinks);
        }
        if written.is_none_or(|written| written.uplinks != uplinks) {
            if uplinks.is_empty() {
                eprintln!(
                    "FULL networking: the host has no IPv4 route to the internet; \
                     sandboxes have no egress until it has one"
                );
            } else {
                eprintln!("FULL networking: egress through {}", uplinks.join(", "));
            }
        }
        self.write_firewall(&uplinks).await?;
        let listings = self.listings().await?;
        self.state.lock().unwrap().written = Some(Written {
            listings,
            uplinks: uplinks.clone(),
        });
        Ok(uplinks)
    }

    /// The interfaces the host routes the internet through: the main table's
    /// default routes, and where the forwarding lookup sends a sandbox's
    /// traffic to [`INTERNET`] (policy routing, a VPN's `0/1` and `128/1`).
    async fn uplinks(&self) -> Result<Vec<String>> {
        let source = Ipv4Addr::from(u32::from(self.subnet.gateway()) + 1);
        let (json, routed) = tokio::join!(
            self.run(IP, &["-j", "-4", "route", "show", "default"], None),
            futures_util::future::join_all(
                INTERNET.map(|destination| self.forwarded(destination, source))
            ),
        );
        let mut uplinks = parse_uplinks(&json?, &self.config.bridge)?;
        for dev in routed.into_iter().flatten() {
            if dev != self.config.bridge && uplink_name_ok(&dev) {
                uplinks.push(dev);
            }
        }
        uplinks.sort();
        uplinks.dedup();
        Ok(uplinks)
    }

    /// The interface the kernel forwards a packet from `source` on the bridge
    /// to `destination` through; `None` if it is host-local or unroutable.
    async fn forwarded(&self, destination: Ipv4Addr, source: Ipv4Addr) -> Option<String> {
        let (destination, source) = (destination.to_string(), source.to_string());
        let args = [
            "-j",
            "-4",
            "route",
            "get",
            &destination,
            "from",
            &source,
            "iif",
            &self.config.bridge,
        ];
        forwarded_device(&self.run(IP, &args, None).await.ok()?)
    }

    async fn listings(&self) -> Result<Listings> {
        tokio::try_join!(
            self.run(NFT, &["list", "table", "inet", TABLE], None),
            // The chain, not the table: the port set changes with every attach
            // and is restored from the state whenever anything is rewritten.
            self.run(NFT, &["list", "chain", "bridge", TABLE, "prerouting"], None),
            self.run(IPTABLES, &["-w", "-S", FORWARD_CHAIN], None),
        )
    }

    async fn jumped(&self) -> bool {
        self.run(
            IPTABLES,
            &["-w", "-C", "FORWARD", "-j", FORWARD_CHAIN],
            None,
        )
        .await
        .is_ok()
    }

    /// (Re)write both nftables tables and the iptables FORWARD acceptance.
    async fn write_firewall(&self, uplinks: &[String]) -> Result<()> {
        let bridge = &self.config.bridge;
        let ports: Vec<Port> = self.state.lock().unwrap().ports.values().cloned().collect();
        self.run(
            NFT,
            &["-f", "-"],
            Some(ruleset(bridge, self.subnet, uplinks, &ports).as_bytes()),
        )
        .await?;
        let jumped = self.jumped().await;
        self.run(
            IPTABLES_RESTORE,
            &["-w", "--noflush"],
            Some(forward_rules(bridge, uplinks, !jumped).as_bytes()),
        )
        .await?;
        Ok(())
    }

    /// The DNS servers to give a sandbox at `address`: `network.dns`, else the
    /// host's upstreams (the first resolv.conf with a usable one), keeping
    /// only those it reaches, through `uplinks`. The firewall drops the
    /// others (a host address, another local network such as Tailscale's
    /// 100.100.100.100), and a resolver that never answers stalls every
    /// lookup for seconds.
    async fn nameservers(&self, address: Ipv4Addr, uplinks: &[String]) -> Result<Vec<Ipv4Addr>> {
        let sources: Vec<Vec<Ipv4Addr>> = if self.config.dns.is_empty() {
            self.resolv
                .iter()
                .filter_map(|path| std::fs::read_to_string(path).ok())
                .map(|contents| upstream_servers(&contents))
                .filter(|servers| !servers.is_empty())
                .collect()
        } else {
            vec![
                self.config
                    .dns
                    .iter()
                    .filter_map(|s| s.parse().ok())
                    .collect(),
            ]
        };
        if sources.is_empty() {
            return Err(fault(
                Code::FailedPrecondition,
                "the host has no IPv4 upstream DNS server; set network.dns in the host config",
            ));
        }
        let mut unreachable = Vec::new();
        for servers in sources {
            let routes = futures_util::future::join_all(
                servers
                    .iter()
                    .map(|server| self.forwarded(*server, address)),
            )
            .await;
            let mut usable = Vec::new();
            for (server, route) in servers.into_iter().zip(routes) {
                match route {
                    Some(dev) if uplinks.contains(&dev) => usable.push(server),
                    Some(dev) => unreachable.push(format!("{server} (through {dev})")),
                    None => unreachable.push(format!("{server} (a host address, or no route)")),
                }
            }
            if !usable.is_empty() {
                return Ok(usable);
            }
        }
        Err(fault(
            Code::FailedPrecondition,
            format!(
                "no DNS server a FULL sandbox can reach: {} not routed through the host's \
                 uplinks ({}); set network.dns in the host config to resolvers that are",
                unreachable.join(", "),
                uplinks.join(", ")
            ),
        ))
    }

    /// Create the namespace and veth pair of an incarnation at `address`, and
    /// pin its port to its MAC and address.
    pub async fn attach(&self, incarnation: &str, address: Ipv4Addr) -> Result<Attachment> {
        self.attach_link(incarnation, address, Link::Veth).await
    }

    /// [`Network::attach`] with either kind of port. A tap gets the same name,
    /// pinning and isolation as a veth, so the firewall cannot tell them apart.
    pub async fn attach_link(
        &self,
        incarnation: &str,
        address: Ipv4Addr,
        link: Link,
    ) -> Result<Attachment> {
        ensure!(self.subnet.contains(address), "address outside the subnet");
        let netns = netns_name(incarnation);
        let port = Port {
            veth: veth_name(incarnation),
            mac: mac_for(incarnation),
            address,
        };
        let resolv_conf = {
            // Under the lock: a rewrite between the state and the element
            // would otherwise replace the set without this port.
            let _firewall = self.firewall.lock().await;
            let uplinks = self.assert_locked().await?;
            let resolv_conf = resolv_conf(&self.nameservers(address, &uplinks).await?);
            self.state
                .lock()
                .unwrap()
                .ports
                .insert(incarnation.into(), port.clone());
            let element = format!("{{ {} }}", port.element());
            self.run(
                NFT,
                &["add", "element", "bridge", TABLE, "ports", &element],
                None,
            )
            .await?;
            resolv_conf
        };
        let Port { veth, mac, .. } = &port;
        let bridge = &self.config.bridge;
        let create = match link {
            Link::Veth => {
                self.run(IP, &["netns", "add", &netns], None).await?;
                format!("link add {veth} type veth peer name eth0 address {mac} netns {netns}")
            }
            Link::Tap { uid, gid } => {
                format!("tuntap add dev {veth} mode tap user {uid} group {gid}")
            }
        };
        let host = format!(
            "{create}\n\
             link set {veth} master {bridge}\n\
             link set dev {veth} type bridge_slave isolated on learning off flood off mcast_flood off\n\
             link set {veth} up\n\
             neigh replace {address} lladdr {mac} dev {bridge} nud permanent\n"
        );
        self.run(IP, &["-batch", "-"], Some(host.as_bytes()))
            .await?;
        self.run(
            BRIDGE_TOOL,
            &["fdb", "replace", mac, "dev", veth, "master", "static"],
            None,
        )
        .await?;
        let attachment = Attachment {
            netns: PathBuf::new(),
            resolv_conf,
            port: veth.clone(),
            tap: matches!(link, Link::Tap { .. }),
            mac: mac.clone(),
            address,
            prefix: self.subnet.prefix(),
            gateway: self.subnet.gateway(),
        };
        if attachment.tap {
            return Ok(attachment);
        }
        let guest = format!(
            "link set lo up\n\
             addr add {address}/{prefix} dev eth0\n\
             link set eth0 up\n\
             route add default via {gateway} dev eth0\n",
            prefix = self.subnet.prefix(),
            gateway = self.subnet.gateway(),
        );
        self.run(IP, &["-n", &netns, "-batch", "-"], Some(guest.as_bytes()))
            .await?;
        Ok(Attachment {
            netns: netns_path(incarnation),
            ..attachment
        })
    }

    /// Remove an incarnation's port pinning, namespace and veth pair or tap.
    /// `address` is its lease, if known: after a restart the in-memory state
    /// no longer names the port, but its neighbour entry is still there.
    /// Idempotent.
    pub async fn detach(&self, incarnation: &str, address: Option<Ipv4Addr>) -> Result<()> {
        {
            let _firewall = self.firewall.lock().await;
            let port = self.state.lock().unwrap().ports.remove(incarnation);
            let port = port.or_else(|| {
                address.map(|address| Port {
                    veth: veth_name(incarnation),
                    mac: mac_for(incarnation),
                    address,
                })
            });
            if let Some(port) = port {
                let element = format!("{{ {} }}", port.element());
                // Gone already if the table was rewritten since.
                let _ = self
                    .run(
                        NFT,
                        &["delete", "element", "bridge", TABLE, "ports", &element],
                        None,
                    )
                    .await;
                let address = port.address.to_string();
                let _ = self
                    .run(
                        IP,
                        &["neigh", "del", &address, "dev", &self.config.bridge],
                        None,
                    )
                    .await;
            }
        }
        detach(&self.config.bridge, incarnation).await
    }

    /// Remove namespaces and host veths of incarnations not in `live`.
    pub async fn sweep(&self, live: &HashSet<String>) -> Result<()> {
        sweep(&self.config.bridge, live).await
    }
}

/// Teardown without a configured network (FULL since disabled): names alone
/// identify what is ours.
pub async fn detach(bridge: &str, incarnation: &str) -> Result<()> {
    let netns = netns_name(incarnation);
    let namespaced = netns_path(incarnation).exists();
    if namespaced {
        run(IP, &["netns", "delete", &netns], None).await?;
    }
    // Deleting the namespace destroys the pair, asynchronously; a host end
    // left behind by an interrupted attach, or a tap (never in a namespace),
    // is removed only if it is still our bridge's port.
    let veth = veth_name(incarnation);
    let link = Path::new("/sys/class/net").join(&veth);
    for _ in 0..if namespaced { 100 } else { 0 } {
        if !link.exists() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    if host_link_master(&veth).await?.as_deref() == Some(bridge) {
        let deleted = run(IP, &["link", "delete", &veth], None).await;
        if deleted.is_err() && link.exists() {
            return deleted.map(drop);
        }
    }
    Ok(())
}

pub async fn sweep(bridge: &str, live: &HashSet<String>) -> Result<()> {
    if let Ok(entries) = std::fs::read_dir(NETNS_DIR) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(incarnation) = name.to_str().and_then(netns_incarnation) else {
                continue;
            };
            if !live.contains(incarnation) {
                eprintln!(
                    "deleting network namespace {} of a stopped incarnation",
                    name.to_string_lossy()
                );
                run(
                    IP,
                    &["netns", "delete", name.to_str().unwrap_or_default()],
                    None,
                )
                .await?;
            }
        }
    }
    let expected: HashSet<String> = live.iter().map(|i| veth_name(i)).collect();
    let Ok(output) = run(IP, &["-j", "link", "show", "master", bridge], None).await else {
        return Ok(()); // no bridge
    };
    let links: serde_json::Value = serde_json::from_slice(&output).unwrap_or_default();
    for link in links.as_array().into_iter().flatten() {
        let name = link["ifname"].as_str().unwrap_or_default();
        if is_veth_name(name) && !expected.contains(name) {
            eprintln!("deleting orphan sandbox link {name}");
            let deleted = run(IP, &["link", "delete", name], None).await;
            // A pair whose namespace was just deleted vanishes on its own.
            if deleted.is_err() && Path::new("/sys/class/net").join(name).exists() {
                deleted?;
            }
        }
    }
    Ok(())
}

async fn host_link_master(name: &str) -> Result<Option<String>> {
    if !Path::new("/sys/class/net").join(name).exists() {
        return Ok(None);
    }
    let output = match run(IP, &["-j", "link", "show", "dev", name], None).await {
        Ok(output) => output,
        // Gone in the meantime.
        Err(_) if !Path::new("/sys/class/net").join(name).exists() => return Ok(None),
        Err(error) => return Err(error),
    };
    let links: serde_json::Value = serde_json::from_slice(&output).context("decode ip link")?;
    Ok(links[0]["master"].as_str().map(str::to_owned))
}

fn trusted_tool(path: &Path) -> Result<()> {
    let resolved = std::fs::canonicalize(path)
        .with_context(|| format!("{} is not installed", path.display()))?;
    let metadata = std::fs::metadata(&resolved)?;
    ensure!(
        metadata.is_file() && metadata.uid() == 0 && metadata.mode() & 0o022 == 0,
        "{} is not a root-owned, unwritable binary",
        resolved.display()
    );
    Ok(())
}

/// Run a host networking tool with a scrubbed environment, bounded.
async fn run(program: &str, args: &[&str], stdin: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut command = Command::new(program);
    command
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LANG", "C.UTF-8")
        .current_dir("/")
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .with_context(|| format!("spawn {program}"))?;
    if let Some(input) = stdin {
        let mut pipe = child.stdin.take().context("stdin")?;
        pipe.write_all(input).await?;
        drop(pipe);
    }
    let output = tokio::time::timeout(COMMAND_TIMEOUT, child.wait_with_output())
        .await
        .with_context(|| format!("{program} timed out"))??;
    if !output.status.success() {
        bail!(
            "{program} {} failed ({}): {}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_and_validation() {
        let config: NetworkConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(config, NetworkConfig::default());
        assert!(!config.full);
        config.validate().unwrap();
        for bad in [
            r#"{"bridge":"-x"}"#,
            r#"{"bridge":"a-very-long-bridge-name"}"#,
            r#"{"bridge":"bsbh0"}"#,
            r#"{"subnet":"10.88.0.1/16"}"#,
            r#"{"subnet":"8.8.0.0/16"}"#,
            r#"{"subnet":"10.88.0.0/31"}"#,
            // Starts private, spans public space (F84).
            r#"{"subnet":"192.168.0.0/15"}"#,
            r#"{"subnet":"172.16.0.0/11"}"#,
            r#"{"dns":["127.0.0.53"]}"#,
            r#"{"dns":["::1"]}"#,
        ] {
            let config: NetworkConfig = serde_json::from_str(bad).unwrap();
            assert!(config.validate().is_err(), "{bad}");
        }
        assert!(serde_json::from_str::<NetworkConfig>(r#"{"ipv6":true}"#).is_err());
    }

    #[test]
    fn allocation_skips_network_gateway_broadcast_and_used() {
        let subnet: Subnet = "10.88.0.0/30".parse().unwrap();
        assert_eq!(subnet.gateway(), Ipv4Addr::new(10, 88, 0, 1));
        let mut used = HashSet::new();
        assert_eq!(subnet.allocate(&used), Some(Ipv4Addr::new(10, 88, 0, 2)));
        used.insert(Ipv4Addr::new(10, 88, 0, 2));
        assert_eq!(subnet.allocate(&used), None);
        let subnet: Subnet = "10.88.0.0/16".parse().unwrap();
        assert!(subnet.contains(Ipv4Addr::new(10, 88, 255, 254)));
        assert!(!subnet.contains(Ipv4Addr::new(10, 89, 0, 1)));
        assert_eq!(subnet.to_string(), "10.88.0.0/16");
    }

    #[test]
    fn names_are_derived_bounded_and_recognized() {
        let id = "2ad32506-a0d0-48e2-8dd5-e49405cb2c9a";
        let veth = veth_name(id);
        assert_eq!(veth.len(), 14);
        assert!(is_veth_name(&veth));
        assert_ne!(veth, veth_name("702a0f9b-2b17-4fe7-a24c-960667d80385"));
        validate_link_name(&veth).unwrap();
        assert_eq!(netns_incarnation(&netns_name(id)), Some(id));
        for other in [
            "bruh-sb-x",
            "bruh-sb-2AD32506-A0D0-48E2-8DD5-E49405CB2C9A",
            "docker-1",
            "cni-1234",
        ] {
            assert_eq!(netns_incarnation(other), None, "{other}");
        }
        for other in ["bsbh", "bsbh01234567890", "veth01234ab", "bsbhABCDEF0123"] {
            assert!(!is_veth_name(other), "{other}");
        }
    }

    #[test]
    fn rules_isolate_the_bridge_and_allow_egress_only_through_uplinks() {
        let uplinks = vec!["enp5s0".to_string(), "wlan0".to_string()];
        let port = Port {
            veth: veth_name("2ad32506-a0d0-48e2-8dd5-e49405cb2c9a"),
            mac: mac_for("2ad32506-a0d0-48e2-8dd5-e49405cb2c9a"),
            address: Ipv4Addr::new(10, 88, 0, 2),
        };
        let rules = ruleset(
            "bruh-sb0",
            "10.88.0.0/16".parse().unwrap(),
            &uplinks,
            std::slice::from_ref(&port),
        );
        assert!(rules.starts_with(
            "add table inet bruh_sandbox\ndelete table inet bruh_sandbox\n\
             add table bridge bruh_sandbox\ndelete table bridge bruh_sandbox\n"
        ));
        for line in [
            // Host addresses, before any DNAT another ruleset does (F6).
            "type filter hook prerouting priority raw",
            r#"iifname "bruh-sb0" fib daddr type local drop"#,
            r#"iifname "bruh-sb0" drop"#,
            // Egress only through an uplink: no Docker bridge, no Tailscale,
            // no other sandbox (F7).
            r#"iifname "bruh-sb0" oifname != { "enp5s0", "wlan0" } drop"#,
            r#"iifname "bruh-sb0" meta nfproto ipv6 drop"#,
            r#"iifname "bruh-sb0" ip saddr != 10.88.0.0/16 drop"#,
            r#"oifname "bruh-sb0" ct state established,related accept"#,
            r#"ip saddr 10.88.0.0/16 oifname { "enp5s0", "wlan0" } masquerade"#,
            // Each port is pinned to its MAC and address (F8).
            "type ifname . ether_addr . ipv4_addr",
            r#"iifname "bsbh*" ether type != { ip, arp } drop"#,
            r#"iifname "bsbh*" ether type ip iifname . ether saddr . ip saddr != @ports drop"#,
            r#"iifname "bsbh*" ether type arp iifname . ether saddr . arp saddr ip != @ports drop"#,
            r#"iifname "bsbh*" ether type arp iifname . arp saddr ether . arp saddr ip != @ports drop"#,
        ] {
            assert!(rules.contains(line), "{line}");
        }
        assert!(rules.contains(&format!(
            "elements = {{ \"{}\" . {} . 10.88.0.2 }}",
            port.veth, port.mac
        )));
        // No default route: no egress at all.
        let offline = ruleset("bruh-sb0", "10.88.0.0/16".parse().unwrap(), &[], &[]);
        assert!(offline.contains("\t\tiifname \"bruh-sb0\" drop\n\t\toifname"));
        assert!(!offline.contains("masquerade"));
        let forward = forward_rules("bruh-sb0", &uplinks, true);
        assert_eq!(
            forward,
            "*filter\n:BRUH-SANDBOX-FORWARD - [0:0]\n\
             -A BRUH-SANDBOX-FORWARD -i bruh-sb0 -o enp5s0 -j ACCEPT\n\
             -A BRUH-SANDBOX-FORWARD -i bruh-sb0 -o wlan0 -j ACCEPT\n\
             -A BRUH-SANDBOX-FORWARD -o bruh-sb0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT\n\
             -I FORWARD 1 -j BRUH-SANDBOX-FORWARD\nCOMMIT\n"
        );
        assert!(!forward_rules("bruh-sb0", &uplinks, false).contains("-I FORWARD"));
        assert!(!forward.contains("! -o"));
    }

    /// The kernel accepts every shape of the generated firewall: `nft -c` and
    /// `iptables-restore --test` check it without committing anything (F1).
    /// Needs root, and passes without checking anything otherwise:
    /// `sudo TEST_BINARY --exact network::tests::the_kernel_accepts_the_generated_firewall`.
    #[tokio::test]
    async fn the_kernel_accepts_the_generated_firewall() {
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skipped: needs root");
            return;
        }
        // The check is real: nft refuses an invalid ruleset in check mode.
        let invalid =
            "table inet bruh_sandbox_check {\n\tchain c {\n\t\toifname != { } drop\n\t}\n}\n";
        assert!(
            run(NFT, &["-c", "-f", "-"], Some(invalid.as_bytes()))
                .await
                .is_err()
        );
        let subnet: Subnet = "10.88.0.0/16".parse().unwrap();
        let ports: Vec<Port> = [
            ("2ad32506-a0d0-48e2-8dd5-e49405cb2c9a", 2),
            ("702a0f9b-2b17-4fe7-a24c-960667d80385", 3),
        ]
        .into_iter()
        .map(|(incarnation, host)| Port {
            veth: veth_name(incarnation),
            mac: mac_for(incarnation),
            address: Ipv4Addr::new(10, 88, 0, host),
        })
        .collect();
        let uplink_sets: [&[&str]; 3] = [&[], &["enp5s0"], &["d0", "eth0.100", "tailscale0"]];
        for uplinks in uplink_sets {
            let uplinks: Vec<String> = uplinks.iter().map(|s| s.to_string()).collect();
            for ports in [&ports[..0], &ports[..1], &ports[..]] {
                let rules = ruleset("bruh-sb0", subnet, &uplinks, ports);
                if let Err(error) = run(NFT, &["-c", "-f", "-"], Some(rules.as_bytes())).await {
                    panic!("{error:#}\n{rules}");
                }
            }
            for jump in [false, true] {
                let rules = forward_rules("bruh-sb0", &uplinks, jump);
                let checked = run(
                    IPTABLES_RESTORE,
                    &["-w", "--test", "--noflush"],
                    Some(rules.as_bytes()),
                )
                .await;
                if let Err(error) = checked {
                    panic!("{error:#}\n{rules}");
                }
            }
        }
    }

    #[test]
    fn uplinks_are_the_default_routes_interfaces() {
        let json = br#"[{"dst":"default","gateway":"192.168.1.1","dev":"enp5s0"},{"dst":"default","dev":"wlan0"},{"dst":"default","dev":"enp5s0"},{"dst":"default","dev":"bruh-sb0"},{"dst":"default","dev":"-bad"}]"#;
        assert_eq!(
            parse_uplinks(json, "bruh-sb0").unwrap(),
            ["enp5s0", "wlan0"]
        );
        assert!(parse_uplinks(b"[]", "bruh-sb0").unwrap().is_empty());
        // A multipath default has only nexthops; VLAN names carry a dot
        // (F52). Wildcards, quotes and our own veths never become uplinks.
        let json = br#"[{"dst":"default","flags":[],"nexthops":[{"gateway":"10.0.0.1","dev":"d0","weight":1},{"gateway":"10.0.1.1","dev":"d1","weight":1}]},{"dst":"default","gateway":"10.0.2.1","dev":"eth0.100"},{"dst":"default","dev":"eth+"},{"dst":"default","dev":"a\"b"},{"dst":"default","dev":"bsbh0123456789"}]"#;
        assert_eq!(
            parse_uplinks(json, "bruh-sb0").unwrap(),
            ["d0", "d1", "eth0.100"]
        );
    }

    #[test]
    fn forwarding_lookups_name_their_output_interface() {
        assert_eq!(
            forwarded_device(br#"[{"dst":"1.1.1.1","from":"10.88.0.2","gateway":"192.168.1.1","dev":"enp5s0","flags":[],"cache":[],"iif":"bruh-sb0"}]"#),
            Some("enp5s0".into())
        );
        assert_eq!(
            forwarded_device(br#"[{"dst":"100.100.100.100","from":"10.88.0.2","dev":"tailscale0","table":"52","iif":"bruh-sb0"}]"#),
            Some("tailscale0".into())
        );
        // A host address is not forwarded at all.
        assert_eq!(
            forwarded_device(br#"[{"type":"local","dst":"192.168.1.22","from":"10.88.0.2","dev":"lo","table":"local","iif":"bruh-sb0"}]"#),
            None
        );
        assert_eq!(forwarded_device(b"[]"), None);
        assert_eq!(forwarded_device(b"garbage"), None);
    }

    #[test]
    fn guest_macs_are_derived_locally_administered_unicast() {
        let mac = mac_for("2ad32506-a0d0-48e2-8dd5-e49405cb2c9a");
        assert!(mac.starts_with("02:") && mac.len() == 17);
        assert_eq!(mac, mac_for("2ad32506-a0d0-48e2-8dd5-e49405cb2c9a"));
        assert_ne!(mac, mac_for("702a0f9b-2b17-4fe7-a24c-960667d80385"));
    }

    #[test]
    fn dns_uses_ipv4_upstreams_never_the_stub() {
        let resolved = "# comment\nnameserver 192.168.1.1\nnameserver fd56::1\nnameserver 127.0.0.53\nsearch x.ts.net\nnameserver 1.1.1.1 # trailing\n";
        assert_eq!(
            upstream_servers(resolved),
            vec![Ipv4Addr::new(192, 168, 1, 1), Ipv4Addr::new(1, 1, 1, 1)]
        );
        assert!(upstream_servers("nameserver 127.0.0.53\n").is_empty());
        let conf = resolv_conf(&[Ipv4Addr::new(1, 1, 1, 1)]);
        assert!(conf.ends_with("nameserver 1.1.1.1\n") && !conf.contains("search"));
    }
}

/// A model of the host's tools for [`Network`]: routes, our nftables tables
/// (the last ruleset written and the port set) and the iptables chain.
#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::collections::{BTreeSet, HashMap};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    pub struct Tools {
        /// `ip -j -4 route show default`.
        pub defaults: String,
        /// `ip -j -4 route get DESTINATION ...`; a missing one fails.
        pub routes: HashMap<Ipv4Addr, String>,
        /// The last `nft -f` ruleset; None: flushed.
        pub ruleset: Option<String>,
        pub forward: Option<String>,
        pub jumped: bool,
        /// The bridge table's port set.
        pub ports: BTreeSet<String>,
        pub writes: usize,
        /// Every call: program, arguments and stdin.
        pub calls: Vec<String>,
    }

    impl Tools {
        pub fn route(&mut self, destination: Ipv4Addr, dev: &str) {
            self.routes.insert(
                destination,
                format!(r#"[{{"dst":"{destination}","dev":"{dev}","iif":"bruh-sb0"}}]"#),
            );
        }
        pub fn local(&mut self, destination: Ipv4Addr) {
            self.routes.insert(
                destination,
                format!(
                    r#"[{{"type":"local","dst":"{destination}","dev":"lo","iif":"bruh-sb0"}}]"#
                ),
            );
        }
        pub fn default_via(&mut self, dev: &str) {
            self.defaults = format!(r#"[{{"dst":"default","gateway":"192.0.2.1","dev":"{dev}"}}]"#);
            for destination in INTERNET {
                self.route(destination, dev);
            }
        }
        pub fn called(&self, prefix: &str) -> bool {
            self.calls.iter().any(|call| call.starts_with(prefix))
        }
    }

    /// The first `nft -f` after `block` waits for `release`; `entered`
    /// reports that it is waiting.
    pub struct Block {
        pub entered: tokio::sync::oneshot::Sender<()>,
        pub release: Arc<tokio::sync::Notify>,
    }

    #[derive(Clone, Default)]
    pub struct Runner {
        pub tools: Arc<Mutex<Tools>>,
        pub block: Arc<Mutex<Option<Block>>>,
    }

    fn elements(ruleset: &str) -> BTreeSet<String> {
        ruleset
            .split_once("elements = { ")
            .and_then(|(_, rest)| rest.split_once(" }\n"))
            .map(|(list, _)| list.split(", ").map(str::to_owned).collect())
            .unwrap_or_default()
    }

    fn element(argument: &str) -> String {
        argument
            .trim_start_matches("{ ")
            .trim_end_matches(" }")
            .to_owned()
    }

    impl super::Runner for Runner {
        fn run<'a>(
            &'a self,
            program: &'a str,
            args: &'a [&'a str],
            stdin: Option<&'a [u8]>,
        ) -> BoxFuture<'a, Vec<u8>> {
            Box::pin(async move {
                let input = String::from_utf8_lossy(stdin.unwrap_or_default()).into_owned();
                let call = format!("{program} {}\n{input}", args.join(" "));
                self.tools.lock().unwrap().calls.push(call);
                let program = program.rsplit('/').next().unwrap();
                if program == "nft" && args == ["-f", "-"] {
                    let block = self.block.lock().unwrap().take();
                    if let Some(block) = block {
                        let _ = block.entered.send(());
                        block.release.notified().await;
                    }
                }
                let mut tools = self.tools.lock().unwrap();
                let fail = || Err(anyhow::anyhow!("{program} {} failed", args.join(" ")));
                Ok(match (program, args) {
                    ("ip", ["-j", "-4", "route", "show", "default"]) => {
                        tools.defaults.clone().into()
                    }
                    ("ip", ["-j", "-4", "route", "get", destination, ..]) => {
                        let destination: Ipv4Addr = destination.parse()?;
                        match tools.routes.get(&destination) {
                            Some(json) => json.clone().into(),
                            None => return fail(),
                        }
                    }
                    ("nft", ["-f", "-"]) => {
                        tools.ports = elements(&input);
                        tools.ruleset = Some(input);
                        tools.writes += 1;
                        Vec::new()
                    }
                    ("nft", ["list", ..]) => match &tools.ruleset {
                        Some(ruleset) => ruleset.clone().into(),
                        None => return fail(),
                    },
                    ("nft", ["add", "element", .., set]) => {
                        tools.ports.insert(element(set));
                        Vec::new()
                    }
                    ("nft", ["delete", "element", .., set]) => {
                        if !tools.ports.remove(&element(set)) {
                            return fail();
                        }
                        Vec::new()
                    }
                    ("iptables", ["-w", "-S", _]) => match &tools.forward {
                        Some(forward) => forward.clone().into(),
                        None => return fail(),
                    },
                    ("iptables", ["-w", "-C", ..]) if tools.jumped => Vec::new(),
                    ("iptables", ["-w", "-C", ..]) => return fail(),
                    ("iptables-restore", _) => {
                        tools.jumped |= input.contains("-I FORWARD 1 ");
                        tools.forward = Some(input);
                        Vec::new()
                    }
                    _ => Vec::new(),
                })
            })
        }
    }

    pub fn config(dns: &[&str]) -> NetworkConfig {
        NetworkConfig {
            full: true,
            dns: dns.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    /// A network over the model, with the host's resolv.conf files `resolv`.
    pub fn network(config: NetworkConfig, resolv: Vec<PathBuf>) -> (Network, Runner) {
        let runner = Runner::default();
        runner.tools.lock().unwrap().default_via("enp5s0");
        let network = Network::with_runner(config, Box::new(runner.clone()), resolv).unwrap();
        (network, runner)
    }
}

#[cfg(test)]
mod state_tests {
    use super::fake::{Block, config, network};
    use super::*;
    use std::sync::Arc;

    const X: &str = "2ad32506-a0d0-48e2-8dd5-e49405cb2c9a";
    const Y: &str = "702a0f9b-2b17-4fe7-a24c-960667d80385";
    const RESOLVER: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 1);

    fn element(incarnation: &str, address: Ipv4Addr) -> String {
        Port {
            veth: veth_name(incarnation),
            mac: mac_for(incarnation),
            address,
        }
        .element()
    }

    /// Rewrites happen when the uplinks move or a listing changes, and only
    /// then (F55); uplinks include where policy routing sends the internet
    /// (F53).
    #[tokio::test]
    async fn the_firewall_is_rewritten_when_uplinks_or_listings_change() {
        let (network, runner) = network(config(&[]), vec![]);
        network.assert_firewall().await.unwrap();
        let tools = || runner.tools.lock().unwrap();
        assert_eq!(tools().writes, 1);
        assert!(
            tools()
                .ruleset
                .as_ref()
                .unwrap()
                .contains(r#"oifname != { "enp5s0" } drop"#)
        );
        assert!(tools().jumped);
        network.assert_firewall().await.unwrap();
        assert_eq!(tools().writes, 1, "nothing changed");
        // Another tool flushed the ruleset.
        tools().ruleset = None;
        network.assert_firewall().await.unwrap();
        assert_eq!(tools().writes, 2);
        // Docker rebuilt FORWARD without our jump.
        tools().jumped = false;
        network.assert_firewall().await.unwrap();
        assert_eq!(tools().writes, 3);
        assert!(tools().jumped);
        // The default route moved.
        tools().default_via("wlan0");
        network.assert_firewall().await.unwrap();
        assert_eq!(tools().writes, 4);
        assert!(
            tools()
                .ruleset
                .as_ref()
                .unwrap()
                .contains(r#"oifname != { "wlan0" } drop"#)
        );
        // A full-tunnel VPN or exit node routes the internet elsewhere than
        // the main table's default: that interface is an uplink too.
        for destination in INTERNET {
            tools().route(destination, "tailscale0");
        }
        network.assert_firewall().await.unwrap();
        assert_eq!(tools().writes, 5);
        let ruleset = tools().ruleset.clone().unwrap();
        assert!(
            ruleset.contains(r#"oifname != { "tailscale0", "wlan0" } drop"#),
            "{ruleset}"
        );
        assert!(
            tools()
                .forward
                .as_ref()
                .unwrap()
                .contains("-o tailscale0 -j ACCEPT")
        );
    }

    /// Attach pins the port and keeps it across rewrites; detach removes the
    /// pinning, also after a restart lost the in-memory state (F55, F47).
    #[tokio::test]
    async fn ports_survive_rewrites_and_leave_with_detach() {
        let (network, runner) = network(config(&["192.168.1.1"]), vec![]);
        let tools = || runner.tools.lock().unwrap();
        tools().route(RESOLVER, "enp5s0");
        let x = Ipv4Addr::new(10, 88, 0, 2);
        let attachment = network.attach(X, x).await.unwrap();
        assert_eq!(attachment.netns, netns_path(X));
        assert!(
            attachment
                .resolv_conf
                .ends_with("nameserver 192.168.1.1\n")
        );
        assert!(tools().ports.contains(&element(X, x)));
        let (veth, mac) = (veth_name(X), mac_for(X));
        assert!(tools().calls.iter().any(|call| call.starts_with("/usr/bin/ip -batch -\n")
            && call.contains(&format!(
                "link set dev {veth} type bridge_slave isolated on learning off flood off mcast_flood off\n"
            ))
            && call.contains(&format!(
                "neigh replace 10.88.0.2 lladdr {mac} dev bruh-sb0 nud permanent\n"
            ))));
        assert!(tools().called(&format!(
            "/usr/bin/bridge fdb replace {mac} dev {veth} master static"
        )));
        assert!(tools().calls.iter().any(|call| call.contains(&format!(
            "link add {veth} type veth peer name eth0 address {mac} netns bruh-sb-{X}"
        ))));
        // A rewrite restores the set from the state.
        tools().default_via("wlan0");
        network.assert_firewall().await.unwrap();
        assert!(tools().ruleset.as_ref().unwrap().contains(&element(X, x)));
        assert!(tools().ports.contains(&element(X, x)));
        network.detach(X, Some(x)).await.unwrap();
        assert!(tools().ports.is_empty());
        assert!(tools().called("/usr/bin/ip neigh del 10.88.0.2 dev bruh-sb0"));
        tools().ruleset = None;
        network.assert_firewall().await.unwrap();
        assert!(!tools().ruleset.as_ref().unwrap().contains(&element(X, x)));
        // After a restart: the lease names the address.
        let (restarted, runner) = super::fake::network(config(&["192.168.1.1"]), vec![]);
        restarted
            .detach(Y, Some(Ipv4Addr::new(10, 88, 0, 3)))
            .await
            .unwrap();
        assert!(
            runner
                .tools
                .lock()
                .unwrap()
                .called("/usr/bin/ip neigh del 10.88.0.3 dev bruh-sb0")
        );
    }

    /// The periodic check rewriting while an attach runs must not commit a
    /// port set without the attached port (F54). Paused time: the clock moves
    /// only once every task is blocked.
    #[tokio::test(start_paused = true)]
    async fn a_rewrite_racing_an_attach_keeps_its_port() {
        let (network, runner) = network(config(&["192.168.1.1"]), vec![]);
        let network = Arc::new(network);
        runner.tools.lock().unwrap().route(RESOLVER, "enp5s0");
        network.assert_firewall().await.unwrap();
        // The default route moves: the next check rewrites, and its write
        // stalls in `nft -f`.
        runner.tools.lock().unwrap().default_via("wlan0");
        runner.tools.lock().unwrap().route(RESOLVER, "wlan0");
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let release = Arc::new(tokio::sync::Notify::new());
        *runner.block.lock().unwrap() = Some(Block {
            entered,
            release: release.clone(),
        });
        let check = tokio::spawn({
            let network = network.clone();
            async move { network.assert_firewall().await }
        });
        waiting.await.unwrap();
        let x = Ipv4Addr::new(10, 88, 0, 2);
        let mut attach = tokio::spawn({
            let network = network.clone();
            async move { network.attach(X, x).await.map(drop) }
        });
        // Let the attach run as far as it can while the rewrite stalls.
        let early = tokio::time::timeout(Duration::from_secs(1), &mut attach).await;
        release.notify_one();
        check.await.unwrap().unwrap();
        match early {
            Ok(done) => done.unwrap().unwrap(),
            Err(_) => attach.await.unwrap().unwrap(),
        }
        let tools = runner.tools.lock().unwrap();
        assert!(
            tools.ports.contains(&element(X, x)),
            "the rewrite dropped the attached port: {:?}",
            tools.ports
        );
    }

    /// A sandbox gets only resolvers it reaches through an uplink: not a host
    /// address, not Tailscale's 100.100.100.100 (F76).
    #[tokio::test]
    async fn dns_servers_are_only_those_a_sandbox_reaches() {
        let dir = tempfile::tempdir().unwrap();
        let resolved = dir.path().join("resolved.conf");
        let system = dir.path().join("resolv.conf");
        std::fs::write(
            &resolved,
            "nameserver 192.168.1.22\nnameserver 100.100.100.100\nnameserver 192.168.1.1\n",
        )
        .unwrap();
        std::fs::write(&system, "nameserver 127.0.0.53\nnameserver 9.9.9.9\n").unwrap();
        let (network, runner) = network(config(&[]), vec![resolved.clone(), system]);
        let tools = || runner.tools.lock().unwrap();
        tools().local(Ipv4Addr::new(192, 168, 1, 22));
        tools().route(Ipv4Addr::new(100, 100, 100, 100), "tailscale0");
        tools().route(RESOLVER, "enp5s0");
        tools().route(Ipv4Addr::new(9, 9, 9, 9), "enp5s0");
        let x = Ipv4Addr::new(10, 88, 0, 2);
        let attachment = network.attach(X, x).await.unwrap();
        assert!(
            attachment
                .resolv_conf
                .ends_with("\nnameserver 192.168.1.1\n"),
            "{}",
            attachment.resolv_conf
        );
        network.detach(X, Some(x)).await.unwrap();
        // Nothing usable in the first file: the next one's.
        std::fs::write(&resolved, "nameserver 100.100.100.100\n").unwrap();
        let attachment = network.attach(X, x).await.unwrap();
        assert!(attachment.resolv_conf.ends_with("\nnameserver 9.9.9.9\n"));
        network.detach(X, Some(x)).await.unwrap();
        // Nothing usable at all: refused before anything is attached.
        let (configured, runner) =
            super::fake::network(config(&["100.100.100.100", "192.168.1.22"]), vec![]);
        runner
            .tools
            .lock()
            .unwrap()
            .route(Ipv4Addr::new(100, 100, 100, 100), "tailscale0");
        runner
            .tools
            .lock()
            .unwrap()
            .local(Ipv4Addr::new(192, 168, 1, 22));
        let error = configured.attach(Y, x).await.unwrap_err();
        assert_eq!(crate::error::code_of(&error), Code::FailedPrecondition);
        let message = format!("{error:#}");
        assert!(
            message.contains("network.dns")
                && message.contains("100.100.100.100 (through tailscale0)")
                && message.contains("192.168.1.22 (a host address, or no route)"),
            "{message}"
        );
        let tools = runner.tools.lock().unwrap();
        assert!(tools.ports.is_empty() && !tools.called("/usr/bin/ip netns add"));
    }
}
