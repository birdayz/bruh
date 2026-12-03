//! The WHATWG URL parser behind `internalBinding('url')`, ported from
//! src/node_url.cc. Node parses with ada's `url_aggregator`, which keeps the
//! serialized href and a set of offsets into it (`ada::url_components`);
//! lib/internal/url.js slices every getter out of the href with those offsets
//! (`urlComponents`, a `Uint32Array(9)`). Here the `url` crate parses and runs
//! the setters (its `quirks` module is the URL Standard's API), and
//! [`components`] derives ada's offsets from its serialization.
//!
//! A serialized URL is always ASCII (hosts are punycode, everything else is
//! percent-encoded), so byte offsets are also UTF-16 offsets.
//!
//! Every function takes well-formed strings: `bindings/url.js` replaces lone
//! surrogates first, as `Utf8Value` does with U+FFFD. Failure is `undefined`;
//! the JavaScript half throws `ERR_INVALID_URL` with Node's shape
//! (`ThrowInvalidURL`).
use rquickjs::{Array, Ctx, Function, IntoJs, Object, Value};
use url::{Position, Url, quirks};

/// `ada::url_components::omitted`.
const OMITTED: u32 = u32::MAX;

/// `url_update_action` in src/node_url.h, as lib/internal/url.js numbers it.
mod action {
    pub const PROTOCOL: u32 = 0;
    pub const HOST: u32 = 1;
    pub const HOSTNAME: u32 = 2;
    pub const PORT: u32 = 3;
    pub const USERNAME: u32 = 4;
    pub const PASSWORD: u32 = 5;
    pub const PATHNAME: u32 = 6;
    pub const SEARCH: u32 = 7;
    pub const HASH: u32 = 8;
    pub const HREF: u32 = 9;
}

/// Install `natives.url`.
pub(crate) fn install<'js>(ctx: &Ctx<'js>, natives: &Object<'js>) -> rquickjs::Result<()> {
    let url = Object::new(ctx.clone())?;
    url.set("parse", Function::new(ctx.clone(), parse)?)?;
    url.set("canParse", Function::new(ctx.clone(), can_parse)?)?;
    url.set("update", Function::new(ctx.clone(), update)?)?;
    url.set("format", Function::new(ctx.clone(), format)?)?;
    url.set(
        "getOrigin",
        Function::new(ctx.clone(), |input: String| {
            Url::parse(&input).ok().map(|url| origin(&url))
        })?,
    )?;
    url.set(
        "domainToASCII",
        Function::new(ctx.clone(), domain_to_ascii)?,
    )?;
    url.set(
        "domainToUnicode",
        Function::new(ctx.clone(), domain_to_unicode)?,
    )?;
    url.set(
        "pathToFileURL",
        Function::new(ctx.clone(), path_to_file_url)?,
    )?;
    natives.set("url", url)?;
    Ok(())
}

/// `[href, ...components]`, what `BindingData::UpdateComponents` writes
/// beside the returned href.
fn parsed<'js>(ctx: &Ctx<'js>, url: &Url) -> rquickjs::Result<Value<'js>> {
    let out = Array::new(ctx.clone())?;
    out.set(0, url.as_str())?;
    for (index, value) in components(url).into_iter().enumerate() {
        out.set(index + 1, value)?;
    }
    Ok(out.into_value())
}

/// ada's `url_components` and `ada::scheme::type` for `url`, as
/// `url_aggregator` would hold them after parsing the same input:
///
/// ```text
/// https://user:pass@example.com:1234/foo/bar?baz#quux
///       |     |    |          | ^^^^|       |   |
///       |     |    |          | |   |       |   `----- hash_start
///       |     |    |          | |   |       `--------- search_start
///       |     |    |          | |   `----------------- pathname_start
///       |     |    |          | `--------------------- port
///       |     |    |          `----------------------- host_end
///       |     |    `---------------------------------- host_start
///       |     `--------------------------------------- username_end
///       `--------------------------------------------- protocol_end
/// ```
///
/// `protocol_end` is past the `:`. With credentials, `username_end` is the
/// `:` before the password (or the `@`) and `host_start` the `@`; without,
/// both are just past `//`. A URL without a host has all three at
/// `protocol_end`; `pathname_start` then skips a `/.` that keeps a path
/// starting with `//` from reading as a host.
fn components(url: &Url) -> [u32; 9] {
    let at = |position: Position| url[..position].len() as u32;
    let protocol_end = url.scheme().len() as u32 + 1;
    let (username_end, host_start, host_end) = if url.has_authority() {
        if !url.username().is_empty() || url.password().is_some() {
            (
                at(Position::AfterUsername),
                at(Position::BeforeHost) - 1,
                at(Position::AfterHost),
            )
        } else {
            (protocol_end + 2, protocol_end + 2, at(Position::AfterHost))
        }
    } else {
        (protocol_end, protocol_end, protocol_end)
    };
    [
        protocol_end,
        username_end,
        host_start,
        host_end,
        url.port().map_or(OMITTED, u32::from),
        at(Position::BeforePath),
        url.query().map_or(OMITTED, |_| at(Position::AfterPath)),
        url.fragment().map_or(OMITTED, |_| at(Position::AfterQuery)),
        scheme_type(url.scheme()),
    ]
}

/// `ada::scheme::type`.
fn scheme_type(scheme: &str) -> u32 {
    match scheme {
        "http" => 0,
        "https" => 2,
        "ws" => 3,
        "ftp" => 4,
        "wss" => 5,
        "file" => 6,
        _ => 1,
    }
}

/// Parse `input` against `base` as ada does.
fn parse_with(input: &str, base: Option<&Url>) -> Option<Url> {
    let mut url = Url::options().base_url(base).parse(input).ok()?;
    encode_opaque_path_space(&mut url);
    encode_path_caret(&mut url);
    Some(url)
}

/// The path percent-encode set includes `^` (a URL Standard change ada
/// implements and the `url` crate predates). Setting the path again with
/// `%5E` keeps it, and re-parsing an already parsed path changes nothing
/// else; a hostless path starting `//` is left alone, since setting it
/// would turn it into a host.
fn encode_path_caret(url: &mut Url) {
    if url.cannot_be_a_base()
        || !url.path().contains('^')
        || (!url.has_authority() && url.path().starts_with("//"))
    {
        return;
    }
    let path = url.path().replace('^', "%5E");
    url.set_path(&path);
}

/// The opaque path state percent-encodes a space right before `?` or `#`
/// (a URL Standard change ada implements and the `url` crate predates), so
/// the path no longer loses it when the query and fragment go.
fn encode_opaque_path_space(url: &mut Url) {
    if url.cannot_be_a_base()
        && (url.query().is_some() || url.fragment().is_some())
        && let Some(path) = url.path().strip_suffix(' ')
    {
        let path = format!("{path}%20");
        url.set_path(&path);
    }
}

/// `parse(input, base)`: `[href, ...components]`, or `undefined` when the
/// base or the input fails to parse.
fn parse<'js>(ctx: Ctx<'js>, input: String, base: Option<String>) -> rquickjs::Result<Value<'js>> {
    let base = match base {
        Some(base) => match parse_with(&base, None) {
            Some(base) => Some(base),
            None => return Ok(Value::new_undefined(ctx)),
        },
        None => None,
    };
    match parse_with(&input, base.as_ref()) {
        Some(url) => parsed(&ctx, &url),
        None => Ok(Value::new_undefined(ctx)),
    }
}

/// `canParse(input, base)`: `ada::can_parse`.
fn can_parse(input: String, base: Option<String>) -> bool {
    match base {
        Some(base) => Url::parse(&base).is_ok_and(|base| parse_with(&input, Some(&base)).is_some()),
        None => Url::parse(&input).is_ok(),
    }
}

/// `update(href, action, value)`: the URL Standard setter for `action` on a
/// reparse of `href`; `false` when the setter refuses (ada's setters return
/// `false`; the search and hash setters never do, nor does the pathname
/// setter here, where ada refuses an opaque path and the `url` crate leaves
/// it unchanged: either way the href stays as it was).
fn update<'js>(
    ctx: Ctx<'js>,
    href: String,
    action: u32,
    value: String,
) -> rquickjs::Result<Value<'js>> {
    // A serialized URL is not always reparsable; fail the update as Node
    // does rather than crash.
    let Some(mut url) = parse_with(&href, None) else {
        return Ok(Value::new_bool(ctx, false));
    };
    let hostless_path =
        (!url.has_authority() && !url.cannot_be_a_base()).then(|| url.path().to_owned());
    let ok = match action {
        action::PATHNAME if hostless_path.is_some() => {
            if let Some(new) = set_hostless_pathname(&url, &value) {
                url = new;
            }
            true
        }
        // The path start state leaves the path of a non-special URL with a
        // host empty; the `url` crate counts an empty host as none and
        // writes `/`.
        action::PATHNAME
            if scheme_type(url.scheme()) == 1
                && !url.cannot_be_a_base()
                && value.chars().all(|c| matches!(c, '\t' | '\n' | '\r')) =>
        {
            url.set_path("");
            true
        }
        action::PATHNAME => {
            quirks::set_pathname(&mut url, &value);
            encode_path_caret(&mut url);
            true
        }
        action::HASH => {
            quirks::set_hash(&mut url, &value);
            true
        }
        action::HOST => quirks::set_host(&mut url, &value).is_ok(),
        action::HOSTNAME => quirks::set_hostname(&mut url, &value).is_ok(),
        action::HREF => parse_with(&value, None).map(|new| url = new).is_some(),
        action::PASSWORD => quirks::set_password(&mut url, &value).is_ok(),
        // A value of only tabs and newlines is empty to the port state, which
        // then leaves the port alone; the `url` crate would clear it.
        action::PORT
            if !value.is_empty() && value.chars().all(|c| matches!(c, '\t' | '\n' | '\r')) =>
        {
            true
        }
        action::PORT => quirks::set_port(&mut url, &value).is_ok(),
        action::PROTOCOL => quirks::set_protocol(&mut url, &value).is_ok(),
        action::SEARCH => {
            quirks::set_search(&mut url, &value);
            true
        }
        action::USERNAME => quirks::set_username(&mut url, &value).is_ok(),
        _ => {
            return Err(rquickjs::Exception::throw_message(
                &ctx,
                "Unsupported URL update action",
            ));
        }
    };
    if !ok {
        return Ok(Value::new_bool(ctx, false));
    }
    // A hostless path starting `//` serializes behind `/.`, which the `url`
    // crate keeps as part of the path once a host is set.
    if matches!(action, action::HOST | action::HOSTNAME)
        && url.has_authority()
        && let Some(path) = hostless_path.filter(|path| path.starts_with("//"))
    {
        let href = format!(
            "{}{path}{}",
            &url[..Position::BeforePath],
            &url[Position::AfterPath..]
        );
        if let Some(new) = parse_with(&href, None) {
            url = new;
        }
    }
    parsed(&ctx, &url)
}

/// The pathname setter on a URL with neither a host nor an opaque path.
/// The `url` crate writes a path starting `//` where the host would go, so
/// this reparses the URL with the new path behind `/.` instead, as the
/// serializer writes it: the path state then sees the value as the setter
/// would, once the characters that would end the path or be trimmed from
/// the href are percent-encoded as the path state encodes them.
fn set_hostless_pathname(url: &Url, value: &str) -> Option<Url> {
    let mut path = String::from("/.");
    if !value.starts_with('/') && !(value.starts_with('\\') && scheme_type(url.scheme()) != 1) {
        path.push('/');
    }
    for c in value.chars() {
        match c {
            '\t' | '\n' | '\r' => {}
            '\0'..=' ' | '?' | '#' => path.push_str(&format!("%{:02X}", c as u32)),
            c => path.push(c),
        }
    }
    parse_with(
        &format!("{}:{path}{}", url.scheme(), &url[Position::AfterPath..]),
        None,
    )
}

/// `format(href, hash, unicode, search, auth)`, behind `url.format(URL, ...)`:
/// `href` without the fragment, query or credentials the flags leave out,
/// and with its host in Unicode when `unicode`. An href that does not
/// reparse comes back unchanged.
fn format(href: String, hash: bool, unicode: bool, search: bool, auth: bool) -> String {
    let Some(mut url) = parse_with(&href, None) else {
        return href;
    };
    if !hash {
        url.set_fragment(None);
    }
    if !search {
        url.set_query(None);
    }
    if !auth {
        // Both refuse only a URL that cannot have credentials, so has none.
        let _ = url.set_username("");
        let _ = url.set_password(None);
    }
    let mut out = url.as_str().to_owned();
    if unicode && let Some(host) = url.host_str() {
        // Node assigns ada::url's host directly, unvalidated; so does this.
        let start = url[..Position::BeforeHost].len();
        out.replace_range(start..start + host.len(), &to_unicode(host));
    }
    out
}

/// `url_aggregator::get_origin`.
fn origin(url: &Url) -> String {
    match scheme_type(url.scheme()) {
        6 => return "null".into(),
        1 => {}
        _ => return format!("{}//{}", quirks::protocol(url), quirks::host(url)),
    }
    if url.scheme() == "blob" {
        let path = url.path();
        if !path.is_empty()
            && let Ok(inner) = Url::parse(path)
            && matches!(scheme_type(inner.scheme()), 0 | 2)
        {
            return format!("{}//{}", quirks::protocol(&inner), quirks::host(&inner));
        }
    }
    "null".into()
}

/// The host `ws://x` takes from `input` through the hostname setter: the
/// special-scheme host parser Node's `domainToASCII` and `domainToUnicode`
/// both start from.
fn special_hostname(input: &str) -> Option<String> {
    let mut url = Url::parse("ws://x").expect("ws://x parses");
    quirks::set_hostname(&mut url, input).ok()?;
    Some(quirks::hostname(&url).to_owned())
}

/// `domainToASCII(input)`: the empty string when the host is invalid.
fn domain_to_ascii(input: String) -> String {
    if input.is_empty() {
        return input;
    }
    special_hostname(&input).unwrap_or_default()
}

/// `domainToUnicode(input)`: as `domainToASCII`, then `ada::idna::to_unicode`.
fn domain_to_unicode(input: String) -> String {
    if input.is_empty() {
        return input;
    }
    special_hostname(&input)
        .map(|host| to_unicode(&host))
        .unwrap_or_default()
}

/// `ada::idna::to_unicode`: every `xn--` label that decodes to a valid,
/// non-ASCII label is decoded; ToUnicode never fails, so any other label is
/// kept as it is.
fn to_unicode(input: &str) -> String {
    input
        .split('.')
        .map(|label| {
            if label.len() > 4 && label[..4].eq_ignore_ascii_case("xn--") && label.is_ascii() {
                let (decoded, result) = idna::domain_to_unicode(label);
                if result.is_ok() && !decoded.is_ascii() && !decoded.contains('.') {
                    return decoded;
                }
            }
            label.to_owned()
        })
        .collect::<Vec<_>>()
        .join(".")
}

/// RFC 1738's unsafe characters, as `lookup_table` in node_url.cc encodes
/// them; every other byte up to `~` stays as it is.
fn encoded(byte: u8) -> Option<&'static str> {
    Some(match byte {
        b'\0' => "%00",
        b'\t' => "%09",
        b'\n' => "%0A",
        b'\r' => "%0D",
        b' ' => "%20",
        b'"' => "%22",
        b'#' => "%23",
        b'%' => "%25",
        b'?' => "%3F",
        b'[' => "%5B",
        b'\\' => "%5C",
        b']' => "%5D",
        b'^' => "%5E",
        b'|' => "%7C",
        b'~' => "%7E",
        _ => return None,
    })
}

/// `EncodePathChars`: `file://` followed by `input`, its unsafe characters
/// percent-encoded and, for Windows, `\` turned into `/`.
fn encode_path_chars(input: &str, windows: bool) -> String {
    let mut out = String::with_capacity(input.len() + 7);
    out.push_str("file://");
    for c in input.chars() {
        if !c.is_ascii() {
            out.push(c);
        } else if windows && c == '\\' {
            out.push('/');
        } else if let Some(escape) = encoded(c as u8) {
            out.push_str(escape);
        } else {
            out.push(c);
        }
    }
    out
}

/// `pathToFileURL(input, windows, hostname)`: `[href, ...components]`, or a
/// number when the URL is invalid: 1 when the path does not parse, 2 when
/// the Windows `hostname` does not (Node's error then carries it as `base`).
fn path_to_file_url<'js>(
    ctx: Ctx<'js>,
    input: String,
    windows: bool,
    hostname: Option<String>,
) -> rquickjs::Result<Value<'js>> {
    let Ok(mut url) = Url::parse(&encode_path_chars(&input, windows)) else {
        return 1.into_js(&ctx);
    };
    if windows && let Some(hostname) = hostname {
        let cleaned: String = hostname
            .chars()
            .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
            .take_while(|c| !matches!(c, '#' | '?' | '/' | '\\'))
            .collect();
        if quirks::set_hostname(&mut url, &cleaned).is_err() {
            return 2.into_js(&ctx);
        }
    }
    parsed(&ctx, &url)
}
