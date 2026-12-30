//! `ValidateVerificationInfo`: where a contract's source code is, and the Docker
//! image that builds it. A proposal that fails stores Go's error, so the texts
//! are the same.

use std::sync::LazyLock;

use gostr::quote;
use regex::Regex;
use sdk::SdkError;

type Result<T, E = String> = std::result::Result<T, E>;

/// `ValidateVerificationInfo`. Go tells no hash from an empty one if there is
/// anything else.
pub(super) fn validate(
    source: &str,
    builder: &str,
    code_hash: Option<&[u8]>,
) -> Result<(), SdkError> {
    check(source, builder, code_hash).map_err(sdk::error::internal)
}

fn check(source: &str, builder: &str, code_hash: Option<&[u8]>) -> Result<()> {
    if source.is_empty() && builder.is_empty() && code_hash.unwrap_or_default().is_empty() {
        return Ok(());
    }
    if source.is_empty() {
        return Err("source is required".to_owned());
    }
    parse_request_uri(&gostr::to_go_bytes(source)).map_err(|e| format!("source: {e}"))?;
    if builder.is_empty() {
        return Err("builder is required".to_owned());
    }
    parse_docker_ref(builder).map_err(|e| format!("builder: {e}"))?;
    if code_hash.is_none() {
        return Err("code hash is required".to_owned());
    }
    Ok(())
}

fn quote_bytes(text: &[u8]) -> String {
    quote(&gostr::from_go_bytes(text))
}

/// `ParseRequestURI` of Go 1.26's `net/url`, of a URL that is not empty.
fn parse_request_uri(url: &[u8]) -> Result<()> {
    check_url(url).map_err(|e| format!("parse {}: {e}", quote_bytes(url)))
}

fn check_url(url: &[u8]) -> Result<()> {
    if url.iter().any(u8::is_ascii_control) {
        return Err("net/url: invalid control character in URL".to_owned());
    }
    if url == b"*" {
        return Ok(());
    }
    let (scheme, rest) = split_scheme(url).ok_or("missing protocol scheme")?;
    let rest = before(rest, b'?');
    if !rest.starts_with(b"/") {
        if scheme.is_empty() {
            return Err("invalid URI for request".to_owned());
        }
        // What follows a scheme can be anything.
        return Ok(());
    }
    let path = match rest.strip_prefix(b"//") {
        Some(rest) if !scheme.is_empty() => {
            let authority = before(rest, b'/');
            check_authority(scheme, authority)?;
            &rest[authority.len()..]
        }
        _ => rest,
    };
    check_escapes(path)
}

/// The part before the first `end`, or all.
fn before(text: &[u8], end: u8) -> &[u8] {
    text.split(|b| *b == end).next().unwrap_or_default()
}

/// `getScheme`. The scheme is empty if there is none, and `None` is an error.
fn split_scheme(url: &[u8]) -> Option<(&[u8], &[u8])> {
    let is_scheme = |b: &u8| b.is_ascii_alphanumeric() || b"+-.".contains(b);
    let end = url.iter().position(|b| !is_scheme(b));
    match end {
        Some(0) if url[0] == b':' => None,
        Some(end) if url[end] == b':' && url[0].is_ascii_alphabetic() => {
            Some((&url[..end], &url[end + 1..]))
        }
        _ => Some((&[], url)),
    }
}

// Path segments and user info preserve literal '+'. Host and zone
// components impose extra constraints on which bytes may be escaped.
fn check_escapes(part: &[u8]) -> Result<()> {
    go_compat_url::path_unescape(part)
        .map(drop)
        .map_err(|error| error.to_string())
}

/// `parseAuthority`.
fn check_authority(scheme: &[u8], authority: &[u8]) -> Result<()> {
    let Some(at) = authority.iter().rposition(|b| *b == b'@') else {
        return check_host(scheme, authority);
    };
    check_host(scheme, &authority[at + 1..])?;
    let user = &authority[..at];
    let is_user = |b: &u8| b.is_ascii_alphanumeric() || b"-._:~!$&'()*+,;=%@".contains(b);
    if !user.iter().all(is_user) {
        return Err("net/url: invalid userinfo".to_owned());
    }
    // The name and the password
    for part in user.splitn(2, |b| *b == b':') {
        check_escapes(part)?;
    }
    Ok(())
}

/// `parseHost`.
fn check_host(scheme: &[u8], host: &[u8]) -> Result<()> {
    let last = |b: u8| host.iter().rposition(|other| *other == b);
    match last(b'[') {
        Some(0) => {
            let end = last(b']').ok_or("missing ']' in host")?;
            check_port(&host[end + 1..])?;
            return check_ip_literal(&host[1..end]);
        }
        Some(_) => return Err("invalid IP-literal".to_owned()),
        None => {}
    }
    if let Some(first) = host.iter().position(|b| *b == b':') {
        let is_web = [&b"http"[..], b"https"]
            .iter()
            .any(|web| scheme.eq_ignore_ascii_case(web));
        // Other URLs may have several hosts with ports.
        let port = if is_web { Some(first) } else { last(b':') };
        check_port(&host[port.unwrap_or(first)..])?;
    }
    unescape(host, Part::Host).map(|_| ())
}

/// `validOptionalPort`.
fn check_port(port: &[u8]) -> Result<()> {
    match port {
        [] => Ok(()),
        [b':', digits @ ..] if digits.iter().all(u8::is_ascii_digit) => Ok(()),
        _ => Err(format!("invalid port {} after host", quote_bytes(port))),
    }
}

/// An address between brackets, which may have a zone after `%25`.
fn check_ip_literal(host: &[u8]) -> Result<()> {
    let zone_at = host.windows(3).position(|part| part == b"%25");
    let (address, zone) = host.split_at(zone_at.unwrap_or(host.len()));
    let mut address = unescape(address, Part::Host)?;
    address.extend(unescape(zone, Part::Zone)?);
    let address = Address(&address);
    if address.check().map_err(|e| format!("invalid host: {e}"))? {
        Ok(())
    } else {
        Err("invalid IP-literal".to_owned())
    }
}

/// `encoding`, as far as the checks differ.
#[derive(Clone, Copy)]
enum Part {
    Host,
    Zone,
}

/// Bytes that a host can have without escaping them.
fn is_host_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"-_.~!$&'()*+,;=:[]<>\"".contains(&b)
}

fn unescape(text: &[u8], part: Part) -> Result<Vec<u8>> {
    let mut decoded = Vec::with_capacity(text.len());
    let mut rest = text;
    loop {
        rest = match rest {
            [] => return Ok(decoded),
            [b'%', after @ ..] => {
                let escape = &rest[..rest.len().min(3)];
                let invalid = || format!("invalid URL escape {}", quote_bytes(escape));
                let digit = |b: &u8| char::from(*b).to_digit(16);
                let [high, low, after @ ..] = after else {
                    return Err(invalid());
                };
                let (Some(high), Some(low)) = (digit(high), digit(low)) else {
                    return Err(invalid());
                };
                let b = u8::try_from(high * 16 + low).map_err(|_| invalid())?;
                let is_allowed = match part {
                    Part::Host => !b.is_ascii() || b == b'%',
                    Part::Zone => b == b'%' || b == b' ' || is_host_byte(b),
                };
                if !is_allowed {
                    return Err(invalid());
                }
                decoded.push(b);
                after
            }
            [b, after @ ..] => {
                if b.is_ascii() && !is_host_byte(*b) {
                    let b = quote_bytes(&[*b]);
                    return Err(format!("invalid character {b} in host name"));
                }
                decoded.push(*b);
                after
            }
        };
    }
}

/// The text of an IP address.
struct Address<'a>(&'a [u8]);

impl Address<'_> {
    fn error<T>(&self, problem: &str, at: &[u8]) -> Result<T> {
        let mut error = format!("ParseAddr({}): {problem}", quote_bytes(self.0));
        if !at.is_empty() {
            error += &format!(" (at {})", quote_bytes(at));
        }
        Err(error)
    }

    /// `ParseAddr` of `net/netip`: whether it is an IPv6 address.
    fn check(&self) -> Result<bool> {
        match self.0.iter().find(|b| b".:%".contains(b)) {
            Some(b'.') => self.check_v4(self.0).map(|()| false),
            Some(b':') => self.check_v6().map(|()| true),
            Some(_) => self.error("missing IPv6 address", b""),
            None => self.error("unable to parse IP", b""),
        }
    }

    /// `parseIPv4Fields`.
    fn check_v4(&self, text: &[u8]) -> Result<()> {
        let (mut value, mut digits, mut fields) = (0, 0, 0);
        for (i, b) in text.iter().enumerate() {
            match b {
                b'0'..=b'9' => {
                    if digits == 1 && value == 0 {
                        return self.error("IPv4 field has octet with leading zero", b"");
                    }
                    value = value * 10 + u32::from(b - b'0');
                    digits += 1;
                    if value > 255 {
                        return self.error("IPv4 field has value >255", b"");
                    }
                }
                b'.' => {
                    if digits == 0 || i + 1 == text.len() {
                        let problem = "IPv4 field must have at least one digit";
                        return self.error(problem, &text[i..]);
                    }
                    if fields == 3 {
                        return self.error("IPv4 address too long", b"");
                    }
                    (value, digits) = (0, 0);
                    fields += 1;
                }
                _ => return self.error("unexpected character", &text[i..]),
            }
        }
        if fields < 3 {
            return self.error("IPv4 address too short", b"");
        }
        Ok(())
    }

    /// `parseIPv6`.
    fn check_v6(&self) -> Result<()> {
        let mut rest = before(self.0, b'%');
        if rest.len() + 1 == self.0.len() {
            return self.error("zone must be a non-empty string", b"");
        }
        let mut has_ellipsis = false;
        if let Some(after) = rest.strip_prefix(b"::") {
            has_ellipsis = true;
            rest = after;
            if rest.is_empty() {
                return Ok(());
            }
        }
        let mut bytes = 0;
        while bytes < 16 {
            let is_digit = |b: &&u8| b.is_ascii_hexdigit();
            let digits = rest.iter().take_while(is_digit).count();
            if digits > 4 {
                return self.error("each group must have 4 or less digits", rest);
            }
            if digits == 0 {
                let problem = "each colon-separated field must have at least one digit";
                return self.error(problem, rest);
            }
            if rest.get(digits) == Some(&b'.') {
                if !has_ellipsis && bytes != 12 {
                    let problem =
                        "embedded IPv4 address must replace the final 2 fields of the address";
                    return self.error(problem, rest);
                }
                if bytes > 12 {
                    let problem =
                        "too many hex fields to fit an embedded IPv4 at the end of the address";
                    return self.error(problem, rest);
                }
                self.check_v4(rest)?;
                rest = b"";
                bytes += 4;
                break;
            }
            bytes += 2;
            rest = &rest[digits..];
            rest = match rest {
                [] => break,
                [b':'] => {
                    return self.error("colon must be followed by more characters", rest);
                }
                [b':', after @ ..] => after,
                _ => return self.error("unexpected character, want colon", rest),
            };
            if let [b':', after @ ..] = rest {
                if has_ellipsis {
                    return self.error("multiple :: in address", rest);
                }
                has_ellipsis = true;
                rest = after;
                if rest.is_empty() {
                    break;
                }
            }
        }
        if !rest.is_empty() {
            return self.error("trailing garbage after address", rest);
        }
        match (bytes < 16, has_ellipsis) {
            (true, false) => self.error("address string too short", b""),
            (false, true) => self.error("the :: must expand to at least one field of zeros", b""),
            _ => Ok(()),
        }
    }
}

/// `ReferenceRegexp` of `distribution/reference` v0.5.0: a name, a tag and a
/// digest.
static REFERENCE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    let part = "(?:[a-zA-Z0-9]|[a-zA-Z0-9][a-zA-Z0-9-]*[a-zA-Z0-9])";
    let host = format!(r"(?:{part}(?:\.{part})*|\[(?:[a-fA-F0-9:]+)\])");
    let path = "[a-z0-9]+(?:(?:[._]|__|[-]+)[a-z0-9]+)*";
    let name = format!("(?:{host}(?::[0-9]+)?/)?{path}(?:/{path})*");
    let tag = "[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}";
    let digest = "[A-Za-z][A-Za-z0-9]*(?:[-_+.][A-Za-z][A-Za-z0-9]*)*[:][0-9A-Fa-f]{32,}";
    Regex::new(&format!("^({name})(?::({tag}))?(?:@({digest}))?$")).ok()
});

/// `ParseDockerRef`. What it does after `ParseNormalizedNamed` cannot fail.
fn parse_docker_ref(text: &str) -> Result<()> {
    const DEFAULT: &str = "docker.io";
    if text.len() == 64 && text.bytes().all(is_lower_hex) {
        return Err(format!(
            "invalid repository name ({text}), cannot specify 64-byte hexadecimal strings"
        ));
    }
    // splitDockerDomain
    let (domain, rest) = match text.split_once('/') {
        Some((domain, rest))
            if domain.contains(['.', ':'])
                || domain == "localhost"
                || go_lower(domain) != domain =>
        {
            (domain, rest)
        }
        _ => (DEFAULT, text),
    };
    let domain = if domain == "index.docker.io" {
        DEFAULT
    } else {
        domain
    };
    let library = if domain == DEFAULT && !rest.contains('/') {
        "library/"
    } else {
        ""
    };
    let rest = format!("{library}{rest}");
    let remote = rest.split(':').next().unwrap_or_default();
    if go_lower(remote) != remote {
        return Err(format!(
            "invalid reference format: repository name ({remote}) must be lowercase"
        ));
    }
    // Parse
    let reference = format!("{domain}/{rest}");
    let invalid = "invalid reference format";
    let pattern = REFERENCE.as_ref().ok_or(invalid)?;
    let Some(parts) = pattern.captures(&reference) else {
        let is_only_case = pattern.is_match(&go_lower(&reference));
        return Err(if is_only_case {
            "repository name must be lowercase".to_owned()
        } else {
            invalid.to_owned()
        });
    };
    if parts.get(1).is_some_and(|name| name.len() > 255) {
        return Err("repository name must not be more than 255 characters".to_owned());
    }
    match parts.get(3) {
        Some(digest) => check_digest(digest.as_str()).map_err(str::to_owned),
        None => Ok(()),
    }
}

fn is_lower_hex(b: u8) -> bool {
    matches!(b, b'0'..=b'9' | b'a'..=b'f')
}

/// `strings.ToLower`, which maps every character alone and replaces bytes that
/// are not UTF-8, but only if it changes a text that is not ASCII.
fn go_lower(text: &str) -> String {
    let runes = gostr::runes(text);
    let mut lower = String::with_capacity(text.len());
    for rune in runes {
        let rune = rune.unwrap_or('\u{fffd}');
        let mut mapped = rune.to_lowercase();
        lower.push(mapped.next().unwrap_or(rune));
    }
    lower
}

/// `Digest.Validate`, of text that has the form of one.
fn check_digest(digest: &str) -> Result<(), &'static str> {
    let (algorithm, encoded) = digest.split_once(':').unwrap_or_default();
    let length = match algorithm {
        "sha256" => 64,
        "sha384" => 96,
        "sha512" => 128,
        _ if algorithm.bytes().any(|b| b.is_ascii_uppercase()) => {
            return Err("invalid checksum digest format");
        }
        _ => return Err("unsupported digest algorithm"),
    };
    if encoded.len() != length {
        return Err("invalid checksum digest length");
    }
    if !encoded.bytes().all(is_lower_hex) {
        return Err("invalid checksum digest format");
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests fail by panicking")]
mod tests {
    use cosmwasm_std::Binary;

    /// Sources and builders, with Go's errors.
    #[test]
    fn finds_the_problems_that_gaia_does() {
        type Cases = Vec<(Binary, Binary)>;
        let fixtures = include_str!("../../testdata/verification.json");
        let [sources, builders]: [Cases; 2] = serde_json::from_str(fixtures).unwrap();
        let sources = sources.iter().map(|case| (true, case));
        let builders = builders.iter().map(|case| (false, case));
        let mut wrong = vec![];
        for (is_source, (text, problem)) in sources.chain(builders) {
            let text = gostr::from_go_bytes(text);
            let (source, builder) = if is_source {
                (&*text, "a")
            } else {
                ("/", &*text)
            };
            let ours = super::check(source, builder, Some(&[]))
                .err()
                .unwrap_or_default();
            if gostr::to_go_bytes(&ours) != problem.as_slice() {
                wrong.push(format!("{ours}\n  not {}", problem.escape_ascii()));
            }
        }
        wrong.sort_by_key(String::len);
        let count = wrong.len();
        wrong.truncate(25);
        assert!(count == 0, "{count}:\n{}", wrong.join("\n"));
    }
}
