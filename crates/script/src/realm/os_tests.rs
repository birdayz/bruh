//! `internalBinding('constants')`, `('os')` and `('credentials')`, and Node's
//! `os` module over them. Expected values come from the C library (through
//! `libc`) and the environment, never from the bindings under test.
use super::tests::eval;

/// Evaluate `script` (a function body returning a string) with
/// `internalBinding(name)` for the bindings these files define, built over
/// fresh natives as `realm::boot` builds them.
fn with_bindings(script: &str) -> String {
    let rt = rquickjs::Runtime::new().unwrap();
    let ctx = rquickjs::Context::full(&rt).unwrap();
    ctx.with(|ctx| {
        let natives = rquickjs::Object::new(ctx.clone()).unwrap();
        natives.set("pid", std::process::id()).unwrap();
        natives.set("constants", super::constants::build(&ctx).unwrap()).unwrap();
        super::os::install(&ctx, &natives, None).unwrap();
        ctx.globals().set("natives", natives).unwrap();
        let source = format!(
            "(() => {{
                const factories = {{}};
                const define = (name, factory) => {{ factories[name] = factory; }};
                {}\n{}\n{}
                const made = {{}};
                const loaders = {{ require() {{ throw new Error('no require here'); }} }};
                const internalBinding = (name) => made[name] ??= factories[name]({{ natives }}, loaders);
                return (() => {{ {script} }})();
            }})()",
            include_str!("bindings/constants.js"),
            include_str!("bindings/os.js"),
            include_str!("bindings/credentials.js"),
        );
        let value: Result<String, _> = ctx.eval(source);
        value.unwrap_or_else(|_| {
            let caught = ctx.catch();
            match caught.as_exception() {
                Some(e) => panic!("{}\n{}", e.message().unwrap_or_default(), e.stack().unwrap_or_default()),
                None => panic!("{caught:?}"),
            }
        })
    })
}

/// The constants on Linux x64 equal what Node v26.12.1 itself reports, key
/// order included: the fixture is a `JSON.stringify` of the real binding.
#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[test]
fn constants_match_node_on_linux() {
    let ours = with_bindings("return JSON.stringify(internalBinding('constants'))");
    // JSON is a JavaScript expression; stringifying it again normalizes it.
    let theirs = with_bindings(&format!(
        "return JSON.stringify({})",
        include_str!("fixtures/constants.linux.json").trim()
    ));
    assert_eq!(ours, theirs);
}

/// test/parallel/test-binding-constants.js.
#[test]
fn constants_are_null_prototype_objects_in_nodes_shape() {
    assert_eq!(
        with_bindings(
            "const c = internalBinding('constants');
            const inherited = Object.getOwnPropertyNames(Object.prototype);
            const plain = [c, c.crypto, c.fs, c.internal, c.os, c.trace, c.zlib, c.os.dlopen, c.os.errno, c.os.signals]
              .every((o) => Object.prototype.toString.call(o) === '[object Object]' && Object.getPrototypeOf(o) === null
                && inherited.every((p) => !(p in o)));
            return [Object.keys(c).sort().join(), Object.keys(c.os).sort().join(), plain, c.zlib.Z_MAX_CHUNK].join(' ')"
        ),
        "crypto,fs,internal,os,trace,zlib UV_UDP_REUSEADDR,dlopen,errno,priority,signals true Infinity"
    );
}

#[cfg(unix)]
#[test]
fn constants_are_this_platforms() {
    assert_eq!(
        with_bindings(
            "const c = internalBinding('constants');
            return [c.os.errno.ENOENT, c.os.errno.EAGAIN, c.os.signals.SIGTERM, c.os.signals.SIGKILL, c.fs.O_CREAT, c.fs.O_APPEND, c.fs.S_IFMT].join()"
        ),
        [
            libc::ENOENT,
            libc::EAGAIN,
            libc::SIGTERM,
            libc::SIGKILL,
            libc::O_CREAT,
            libc::O_APPEND,
            libc::S_IFMT as i32
        ]
        .map(|v| v.to_string())
        .join(",")
    );
}

/// test/parallel/test-os.js, the parts that hold for any Unix host, and
/// os.constants.signals frozen (test-os-constants-signals.js).
#[cfg(unix)]
#[test]
fn nodes_os_module_reports_this_host() {
    let out = eval(
        "const os = require('os');
        const types = [os.hostname(), os.type(), os.release(), os.version(), os.machine(), os.homedir(), os.tmpdir()]
          .every((s) => typeof s === 'string' && s.length > 0);
        const cpus = os.cpus();
        const cpuShape = cpus.length > 0 && cpus.every((c) => typeof c.model === 'string' && typeof c.speed === 'number'
          && ['user', 'nice', 'sys', 'idle', 'irq'].every((k) => typeof c.times[k] === 'number'));
        const nets = Object.values(os.networkInterfaces()).flat();
        const netShape = nets.every((n) => typeof n.address === 'string' && /^(IPv4|IPv6)$/.test(n.family)
          && /^([0-9a-f]{2}:){5}[0-9a-f]{2}$/.test(n.mac) && typeof n.internal === 'boolean' && 'cidr' in n);
        const lo = (os.networkInterfaces().lo || []).filter((e) => e.address === '127.0.0.1');
        const loOk = lo.length === 0 || JSON.stringify(lo) === JSON.stringify([{ address: '127.0.0.1', netmask: '255.0.0.0',
          family: 'IPv4', mac: '00:00:00:00:00:00', internal: true, cidr: '127.0.0.1/8' }]);
        let frozen = false;
        try { os.constants.signals.FOOBAR = 1337; } catch (e) { frozen = e instanceof TypeError; }
        const prims = `${os.hostname}` === os.hostname() && `${os.homedir}` === os.homedir() && `${os.machine}` === os.machine()
          && +os.totalmem === os.totalmem() && typeof +os.uptime === 'number' && `${os.endianness}` === os.endianness();
        return JSON.stringify([types, cpuShape, netShape, loOk, frozen, prims, os.uptime() > 0, os.loadavg().length,
          os.totalmem() > 0, os.freemem() > 0, os.availableParallelism() > 0, os.endianness(), os.EOL, os.devNull]);",
    )
    .unwrap();
    let endian = if cfg!(target_endian = "big") {
        "BE"
    } else {
        "LE"
    };
    assert_eq!(
        out,
        format!(
            r#"[true,true,true,true,true,true,true,3,true,true,true,"{endian}","\n","/dev/null"]"#
        )
    );
}

#[cfg(unix)]
#[test]
fn os_values_are_the_c_librarys() {
    let mut name = [0 as libc::c_char; 256];
    let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
    unsafe {
        libc::gethostname(name.as_mut_ptr(), name.len());
        libc::uname(&mut uts);
    }
    let text = |chars: &[libc::c_char]| {
        unsafe { std::ffi::CStr::from_ptr(chars.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    };
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let priority = unsafe { libc::getpriority(libc::PRIO_PROCESS as _, 0) };
    let mut expected = serde_json::json!([
        text(&name),
        text(&uts.sysname),
        text(&uts.release),
        text(&uts.version),
        text(&uts.machine),
        uid,
        gid,
        priority,
        std::env::var("HOME").ok(),
    ]);
    let out = eval(
        "const os = require('os'); const u = os.userInfo();
        return JSON.stringify([os.hostname(), os.type(), os.release(), os.version(), os.machine(), u.uid, u.gid,
          os.getPriority(), os.homedir()]);",
    )
    .unwrap();
    let actual: serde_json::Value = serde_json::from_str(&out).unwrap();
    if expected[8].is_null() {
        // No HOME: uv_os_homedir falls back to the passwd entry.
        assert!(actual[8].is_string());
        expected[8] = actual[8].clone();
    }
    assert_eq!(actual, expected);
}

/// Failures reach the script as Node's ERR_SYSTEM_ERROR, with libuv's code
/// and message; userInfo's options getter runs, and its exception escapes
/// (test-os-userinfo-handles-getter-errors.js).
#[cfg(target_os = "linux")]
#[test]
fn os_errors_have_nodes_shape() {
    let out = eval(
        "const os = require('os');
        const caught = (f) => { try { f(); return 'no error'; } catch (e) { return [e.name, e.code, e.message, JSON.stringify(e.info), e.errno, e.syscall]; } };
        return JSON.stringify([
          caught(() => os.getPriority(-1)),
          caught(() => os.getPriority(2 ** 31 - 1)),
          caught(() => os.userInfo({ get encoding() { throw new Error('xyz'); } })),
          caught(() => os.getPriority(3.14)),
        ]);",
    )
    .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&out).unwrap(),
        serde_json::json!([
            [
                "SystemError",
                "ERR_SYSTEM_ERROR",
                "A system error occurred: uv_os_getpriority returned ESRCH (no such process)",
                r#"{"errno":-3,"code":"ESRCH","message":"no such process","syscall":"uv_os_getpriority"}"#,
                -3,
                "uv_os_getpriority"
            ],
            [
                "SystemError",
                "ERR_SYSTEM_ERROR",
                "A system error occurred: uv_os_getpriority returned ESRCH (no such process)",
                r#"{"errno":-3,"code":"ESRCH","message":"no such process","syscall":"uv_os_getpriority"}"#,
                -3,
                "uv_os_getpriority"
            ],
            ["Error", null, "xyz", null, null, null],
            [
                "RangeError",
                "ERR_OUT_OF_RANGE",
                "The value of \"pid\" is out of range. It must be an integer. Received 3.14",
                null,
                null,
                null
            ],
        ])
    );
}

/// setPriority never changes a priority: it fails as an unprivileged
/// setpriority(2) does, after Node's and libuv's own checks; setting the
/// current priority is a no-op that succeeds.
#[cfg(target_os = "linux")]
#[test]
fn set_priority_refuses_without_changing_anything() {
    let before = unsafe { libc::getpriority(libc::PRIO_PROCESS as _, 0) };
    let script = format!("const pid = {};", std::process::id())
        + "const os = require('os');
        const caught = (f) => { try { f(); return 'ok'; } catch (e) { return [e.code, e.info && e.info.code, e.info && e.info.syscall]; } };
        const current = os.getPriority();
        return JSON.stringify([
          caught(() => os.setPriority(current)),
          caught(() => os.setPriority(0, current === 19 ? 18 : 19)),
          caught(() => os.setPriority(pid, current === -20 ? -19 : -20)),
          caught(() => os.setPriority(1, current === 5 ? 6 : 5)),
          caught(() => os.setPriority(2 ** 31 - 1, 0)),
          caught(() => os.setPriority(-21)),
          os.getPriority() === current,
        ]);";
    let out = eval(&script).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&out).unwrap(),
        serde_json::json!([
            "ok",
            ["ERR_SYSTEM_ERROR", "EACCES", "uv_os_setpriority"],
            ["ERR_SYSTEM_ERROR", "EACCES", "uv_os_setpriority"],
            ["ERR_SYSTEM_ERROR", "EPERM", "uv_os_setpriority"],
            ["ERR_SYSTEM_ERROR", "ESRCH", "uv_os_setpriority"],
            ["ERR_OUT_OF_RANGE", null, null],
            true,
        ])
    );
    assert_eq!(
        unsafe { libc::getpriority(libc::PRIO_PROCESS as _, 0) },
        before
    );
}

/// The ids are the process's; the setters resolve names as Node does and
/// refuse any change with setuid(2)'s EPERM, never calling it.
#[cfg(unix)]
#[test]
fn credentials_read_ids_and_refuse_changes() {
    let (uid, euid, gid, egid) = unsafe {
        (
            libc::getuid(),
            libc::geteuid(),
            libc::getgid(),
            libc::getegid(),
        )
    };
    let out = with_bindings(
        "const c = internalBinding('credentials');
        const caught = (f) => { try { return f(); } catch (e) { return [e.message, e.errno, e.code, e.syscall]; } };
        const other = c.getuid() === 0 ? 1 : 0;
        return JSON.stringify([
          c.implementsPosixCredentials, c.getuid(), c.geteuid(), c.getgid(), c.getegid(),
          c.getgroups().includes(c.getegid()),
          caught(() => c.setuid('fhqwhgadshgnsdhjsdbkhsdabkfabkveyb')),
          caught(() => c.setgid('fhqwhgadshgnsdhjsdbkhsdabkfabkveyb')),
          caught(() => c.seteuid(c.geteuid())),
          caught(() => c.setuid(other)),
          caught(() => c.setegid(c.getegid() === 0 ? 1 : 0)),
          caught(() => c.setgroups([c.getegid(), 'fhqwhgadshgnsdhjsdbkhsdabkfabkveyb'])),
          caught(() => c.setgroups([c.getegid()])),
          caught(() => c.initgroups(4000000000, 0)),
          caught(() => c.initgroups('fhqwhgadshgnsdhjsdbkhsdabkfabkveyb', 0)),
          caught(() => c.initgroups(c.getuid(), 'fhqwhgadshgnsdhjsdbkhsdabkfabkveyb')),
          c.getuid(),
        ]);",
    );
    let refused =
        |syscall: &str| serde_json::json!(["EPERM, Operation not permitted", 1, "EPERM", syscall]);
    // SAFETY: getpwuid's result is only tested for null.
    let uid_has_name = unsafe { !libc::getpwuid(uid).is_null() };
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&out).unwrap(),
        serde_json::json!([
            true,
            uid,
            euid,
            gid,
            egid,
            true,
            1,
            1,
            0,
            refused("setuid"),
            refused("setegid"),
            2,
            refused("setgroups"),
            // A uid is looked up (4000000000 is no user; macOS's nobody is
            // 4294967294); a user name is passed to initgroups as is.
            1,
            refused("initgroups"),
            if uid_has_name { 2 } else { 1 },
            uid,
        ])
    );
    assert_eq!(
        unsafe {
            (
                libc::getuid(),
                libc::geteuid(),
                libc::getgid(),
                libc::getegid(),
            )
        },
        (uid, euid, gid, egid)
    );
}

/// safeGetenv and getTempDir read the real environment (unless the process
/// runs setuid), TMPDIR then TMP then TEMP, one trailing slash dropped.
#[cfg(unix)]
#[test]
fn credentials_read_the_environment() {
    let out = with_bindings(
        "const c = internalBinding('credentials');
        return JSON.stringify([c.safeGetenv('PATH'), c.safeGetenv('BRUH_SURELY_UNSET_VARIABLE') === undefined, c.getTempDir() ?? null]);",
    );
    let temp = ["TMPDIR", "TMP", "TEMP"]
        .iter()
        .find_map(|key| std::env::var(key).ok().filter(|v| !v.is_empty()))
        .map(|dir| {
            if dir.len() > 1 && dir.ends_with('/') {
                dir[..dir.len() - 1].to_string()
            } else {
                dir
            }
        });
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&out).unwrap(),
        serde_json::json!([std::env::var("PATH").ok(), true, temp])
    );
}

/// libuv's inet_ntop6 (BIND's), which `networkInterfaces` formats with.
#[test]
fn ipv6_addresses_format_as_libuv_does() {
    let parse = |text: &str| text.parse::<std::net::Ipv6Addr>().unwrap().octets();
    for (address, expected) in [
        ("::", "::"),
        ("::1", "::1"),
        ("1::", "1::"),
        ("fe80::b62e:99ff:fe9b:965f", "fe80::b62e:99ff:fe9b:965f"),
        ("ffff:ffff:ffff:ffff::", "ffff:ffff:ffff:ffff::"),
        ("1:0:0:2:0:0:0:3", "1:0:0:2::3"),
        ("1:0:2:0:3:0:4:0", "1:0:2:0:3:0:4:0"),
        ("::ffff:1.2.3.4", "::ffff:1.2.3.4"),
        ("::1.2.3.4", "::1.2.3.4"),
        (
            "2a02:8071:5950:a80:b62e:99ff:fe9b:965f",
            "2a02:8071:5950:a80:b62e:99ff:fe9b:965f",
        ),
    ] {
        assert_eq!(super::os::ntop6(parse(address)), expected, "{address}");
    }
}

/// libuv's /proc/cpuinfo reading: each processor block's model line, slot 0
/// "unknown" for CPUs it names none for, and (libuv's loop running one slot
/// past its match) every CPU reported with the first model found.
#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    not(any(
        target_arch = "powerpc64",
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "mips",
        target_arch = "mips64",
        target_arch = "loongarch64"
    ))
))]
#[test]
fn cpu_models_are_read_as_libuv_reads_them() {
    let cpuinfo = "processor\t: 0\nvendor_id\t: X\nmodel name\t: Big Core\nflags\t\t: a\n\n\
        processor\t: 1\nmodel name\t: Little Core\n\n\
        processor\t: 2\nvendor_id\t: X\n\n";
    let mut model_of = std::collections::BTreeMap::new();
    let models = super::sys::cpu_models(cpuinfo, 3, &mut model_of);
    let names: Vec<&str> = (0..3)
        .map(|cpu| models[model_of.get(&cpu).copied().unwrap_or(0)].as_str())
        .collect();
    assert_eq!(names, ["Big Core", "Big Core", "unknown"]);
}
