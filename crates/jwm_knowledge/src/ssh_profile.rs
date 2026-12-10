//! Restricted OpenSSH connection profiles. No shell evaluation or remote commands.
//! Supports -p/-i/-l/-J and -o IdentityFile, IdentitiesOnly, ProxyJump,
//! HostName, User, Port, AddressFamily. Security/host-key policy belongs to the
//! transport. Existing SSH config remains inherited. Identity `~/` expansion is
//! performed by OpenSSH, never by this parser. Unknown long/GNU flags are rejected.
use serde::Serialize;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Error {}
fn bad(message: &str) -> Error {
    Error(message.into())
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Destination {
    pub user: Option<String>,
    pub host: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Jump {
    pub destination: Destination,
    pub port: u16,
    explicit_port: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Profile {
    destination: Destination,
    port: Option<u16>,
    hostname: Option<String>,
    identities: Vec<String>,
    jumps: Vec<Jump>,
    jumps_explicit: bool,
    identities_only: Option<bool>,
    address_family: Option<String>,
    root: String,
}
fn clean(s: &str) -> bool {
    !s.is_empty() && !s.chars().any(char::is_control)
}
fn user(s: &str) -> bool {
    clean(s)
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
        && !s.starts_with('-')
}
fn host(s: &str) -> bool {
    clean(s)
        && !s.starts_with('-')
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.:-".contains(&c))
}
fn destination(s: &str) -> Result<Destination, Error> {
    let (u, h) = match s.split_once('@') {
        Some((u, h)) if user(u) => (Some(u.into()), h),
        Some(_) => return Err(bad("Invalid SSH user")),
        None => (None, s),
    };
    let h = if h.starts_with('[') && h.ends_with(']') {
        &h[1..h.len() - 1]
    } else {
        h
    };
    if !host(h) || (h.contains(':') && h.parse::<std::net::Ipv6Addr>().is_err()) {
        return Err(bad("Invalid SSH host"));
    }
    Ok(Destination {
        user: u,
        host: h.into(),
    })
}
fn port(s: &str) -> Result<u16, Error> {
    s.parse::<u16>()
        .ok()
        .filter(|p| *p > 0)
        .ok_or_else(|| bad("Invalid SSH port"))
}
fn jumps(s: &str) -> Result<Vec<Jump>, Error> {
    if s == "none" {
        return Ok(vec![]);
    }
    s.split(',')
        .map(|s| {
            let at = s.rfind('@').map_or(0, |i| i + 1);
            let h = &s[at..];
            let split = if h.starts_with('[') {
                h.find(']').and_then(|i| {
                    if h.as_bytes().get(i + 1) == Some(&b':') {
                        Some(at + i + 1)
                    } else {
                        None
                    }
                })
            } else if h.matches(':').count() == 1 {
                s.rfind(':')
            } else {
                None
            };
            let (d, p) = match split {
                Some(i) => (destination(&s[..i])?, port(&s[i + 1..])?),
                None => (destination(s)?, 22),
            };
            Ok(Jump {
                destination: d,
                port: p,
                explicit_port: split.is_some(),
            })
        })
        .collect()
}
// A small POSIX word lexer, deliberately without expansions, execution or comments.
fn words(s: &str) -> Result<Vec<String>, Error> {
    if s.len() > 16384 || s.chars().any(|c| c.is_control() && c != '\t') {
        return Err(bad("Invalid SSH command"));
    }
    let mut out = vec![];
    let mut word = String::new();
    let mut quote = None;
    let mut escape = false;
    let mut started = false;
    for c in s.chars() {
        if escape {
            if quote == Some('"') && !['$', '`', '\\', '"'].contains(&c) {
                word.push('\\');
            }
            word.push(c);
            escape = false;
            started = true;
            continue;
        }
        if c == '\\' && quote != Some('\'') {
            escape = true;
            started = true;
            continue;
        }
        if let Some(q) = quote {
            if c == q {
                quote = None
            } else {
                word.push(c)
            };
            continue;
        }
        if c == '\'' || c == '"' {
            quote = Some(c);
            started = true
        } else if c.is_whitespace() {
            if started {
                out.push(std::mem::take(&mut word));
                started = false
            }
        } else {
            word.push(c);
            started = true
        }
    }
    if escape || quote.is_some() {
        return Err(bad("Unclosed SSH quoting"));
    }
    if started {
        out.push(word)
    }
    Ok(out)
}
impl Profile {
    pub fn parse(command: &str, root: &str) -> Result<Self, Error> {
        if !clean(root) || !root.starts_with('/') || root.split('/').any(|p| p == "..") {
            return Err(bad("SSH root must be an absolute path without traversal"));
        }
        let root = format!(
            "/{}",
            root.split('/')
                .filter(|p| !p.is_empty() && *p != ".")
                .collect::<Vec<_>>()
                .join("/")
        );
        let tokens = words(command)?;
        if tokens.first().map(String::as_str) != Some("ssh") {
            return Err(bad("Expected ssh command"));
        }
        let mut result = Self {
            destination: Destination {
                user: None,
                host: String::new(),
            },
            port: None,
            hostname: None,
            identities: vec![],
            jumps: vec![],
            jumps_explicit: false,
            identities_only: None,
            address_family: None,
            root,
        };
        let mut target = None;
        let mut login = None;
        let mut hostname = None;
        let mut seen = std::collections::BTreeSet::new();
        let mut i = 1;
        while i < tokens.len() {
            let token = &tokens[i];
            if let Some((flag, tail)) = ["-p", "-i", "-l", "-J", "-o"]
                .iter()
                .find_map(|flag| token.strip_prefix(flag).map(|tail| (*flag, tail)))
            {
                let value = if tail.is_empty() {
                    i += 1;
                    tokens
                        .get(i)
                        .ok_or_else(|| bad("Missing SSH option value"))?
                        .as_str()
                } else {
                    tail
                };
                if !clean(value) {
                    return Err(bad("Invalid SSH option value"));
                }
                let scalar = match flag {
                    "-p" => "port".to_string(),
                    "-l" => "user".to_string(),
                    "-J" => "proxyjump".to_string(),
                    "-i" => "identityfile".to_string(),
                    _ => value
                        .split(['=', ' ', '\t'])
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase(),
                };
                if scalar != "identityfile" && !seen.insert(scalar) {
                    return Err(bad("Duplicate SSH scalar option"));
                }
                match flag {
                    "-p" => result.port = Some(port(value)?),
                    "-l" => {
                        if !user(value) {
                            return Err(bad("Invalid SSH user"));
                        }
                        login = Some(value.into())
                    }
                    "-i" => result.identity(value)?,
                    "-J" => {
                        result.jumps = jumps(value)?;
                        result.jumps_explicit = true;
                    }
                    "-o" => {
                        let (key, val) = value
                            .split_once(['=', ' ', '\t'])
                            .ok_or_else(|| bad("Missing SSH option value"))?;
                        let val = val.trim_start_matches(['=', ' ', '\t']);
                        match key.to_ascii_lowercase().as_str() {
                            "port" => result.port = Some(port(val)?),
                            "user" => {
                                if !user(val) {
                                    return Err(bad("Invalid SSH user"));
                                }
                                login = Some(val.into())
                            }
                            "hostname" => {
                                let d = destination(val)?;
                                if d.user.is_some() {
                                    return Err(bad("Invalid HostName"));
                                }
                                hostname = Some(d.host)
                            }
                            "identityfile" => result.identity(val)?,
                            "proxyjump" => {
                                result.jumps = jumps(val)?;
                                result.jumps_explicit = true;
                            }
                            "identitiesonly" => {
                                result.identities_only =
                                    Some(match val.to_ascii_lowercase().as_str() {
                                        "yes" => true,
                                        "no" => false,
                                        _ => return Err(bad("Invalid IdentitiesOnly")),
                                    })
                            }
                            "addressfamily" => {
                                let v = val.to_ascii_lowercase();
                                if !["any", "inet", "inet6"].contains(&v.as_str()) {
                                    return Err(bad("Invalid AddressFamily"));
                                }
                                result.address_family = Some(v)
                            }
                            _ => return Err(bad("Unsupported SSH option")),
                        }
                    }
                    _ => unreachable!(),
                }
            } else {
                if target.is_some() {
                    return Err(bad("Remote commands are forbidden"));
                }
                target = Some(destination(token)?);
            }
            i += 1;
        }
        result.destination = target.ok_or_else(|| bad("Missing SSH host"))?;
        if let Some(u) = login {
            result.destination.user = Some(u)
        }
        if let Some(h) = hostname {
            result.hostname = Some(h)
        }
        Ok(result)
    }
    fn identity(&mut self, s: &str) -> Result<(), Error> {
        if !clean(s) || s.starts_with('-') || s.contains('%') {
            return Err(bad("Invalid identity path"));
        }
        if !self.identities.iter().any(|v| v == s) {
            self.identities.push(s.into())
        }
        Ok(())
    }
    pub fn destination(&self) -> &Destination {
        &self.destination
    }
    pub fn port(&self) -> u16 {
        self.port.unwrap_or(22)
    }
    /// None preserves the port inherited from an existing SSH Host alias.
    pub fn explicit_port(&self) -> Option<u16> {
        self.port
    }
    pub fn identities(&self) -> &[String] {
        &self.identities
    }
    pub fn jumps(&self) -> &[Jump] {
        &self.jumps
    }
    pub fn root(&self) -> &str {
        &self.root
    }
    /// Connection arguments only. Callers supply fixed transport/security options and remote protocol.
    pub fn argv(&self) -> Vec<String> {
        let mut a = vec![];
        if let Some(p) = self.port {
            a.extend(["-p".into(), p.to_string()]);
        }
        if let Some(h) = &self.hostname {
            a.extend(["-o".into(), format!("HostName={h}")]);
        }
        if let Some(u) = &self.destination.user {
            a.extend(["-l".into(), u.clone()])
        }
        for p in &self.identities {
            a.extend(["-i".into(), p.clone()])
        }
        if self.jumps_explicit {
            a.extend([
                "-J".into(),
                self.jumps
                    .iter()
                    .map(|j| {
                        if j.explicit_port {
                            format!("{}:{}", render(&j.destination), j.port)
                        } else {
                            render(&j.destination)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(","),
            ])
        }
        if self.jumps_explicit && self.jumps.is_empty() {
            *a.last_mut().expect("jump argument") = "none".into();
        }
        if let Some(v) = self.identities_only {
            a.extend([
                "-o".into(),
                format!("IdentitiesOnly={}", if v { "yes" } else { "no" }),
            ])
        }
        if let Some(v) = &self.address_family {
            a.extend(["-o".into(), format!("AddressFamily={v}")])
        }
        a.push(self.destination.host.clone());
        a
    }
    /// A normalized shell-quoted display command. Execute `argv`, never this string.
    pub fn command(&self) -> String {
        std::iter::once("ssh".to_string())
            .chain(self.argv())
            .map(|s| format!("'{}'", s.replace('\'', "'\\''")))
            .collect::<Vec<_>>()
            .join(" ")
    }
    /// Reserved, profile-isolated DNS name. No user-provided alias is accepted here.
    pub fn is_alias(server: &str) -> bool {
        let Some(hash) = server
            .strip_prefix("jwm-")
            .and_then(|s| s.strip_suffix(".invalid"))
        else {
            return false;
        };
        hash.len() == 56
            && hash
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    }
    #[cfg(all(target_os = "linux", feature = "local"))]
    pub fn root_uri(&self) -> String {
        let mut path = String::new();
        for b in self.root.bytes() {
            if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
                path.push(b as char)
            } else {
                use std::fmt::Write;
                write!(&mut path, "%{b:02X}").expect("string write");
            }
        }
        format!("sftp://{}{path}", self.alias())
    }
    pub fn display(&self) -> String {
        let destination = render(&self.destination);
        match self.explicit_port() {
            Some(port) => format!("{destination}:{port}{}", self.root),
            None => format!("{destination}{}", self.root),
        }
    }
    #[cfg(all(target_os = "linux", feature = "local"))]
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("serializable profile")
    }
    #[cfg(all(target_os = "linux", feature = "local"))]
    pub fn alias(&self) -> String {
        use sha2::{Digest, Sha256};
        let hash = Sha256::digest(self.to_json().as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        format!("jwm-{}.invalid", &hash[..56])
    }
    #[cfg(all(target_os = "linux", feature = "local"))]
    pub fn from_json(json: &str) -> Result<Self, Error> {
        if json.len() > 65536 {
            return Err(bad("Profile JSON too large"));
        }
        let v: serde_json::Value =
            serde_json::from_str(json).map_err(|_| bad("Invalid profile JSON"))?;
        // Reconstruct only through the validating parser and demand canonical serialization.
        let d = v
            .get("destination")
            .ok_or_else(|| bad("Missing destination"))?;
        let h = d
            .get("host")
            .and_then(|x| x.as_str())
            .ok_or_else(|| bad("Missing host"))?;
        let mut args = vec!["ssh".to_string(), h.to_string()];
        if let Some(u) = d.get("user").and_then(|x| x.as_str()) {
            args.extend(["-l".into(), u.into()])
        }
        if let Some(p) = v["port"].as_u64() {
            args.extend(["-p".into(), p.to_string()]);
        }
        if let Some(h) = v["hostname"].as_str() {
            args.extend(["-o".into(), format!("HostName={h}")]);
        }
        for p in v["identities"]
            .as_array()
            .ok_or_else(|| bad("Missing identities"))?
        {
            args.extend([
                "-i".into(),
                p.as_str().ok_or_else(|| bad("Invalid identity"))?.into(),
            ])
        }
        let js = v["jumps"].as_array().ok_or_else(|| bad("Missing jumps"))?;
        if v["jumps_explicit"].as_bool() == Some(true) {
            let mut chain = vec![];
            for j in js {
                let d = &j["destination"];
                let h = d["host"].as_str().ok_or_else(|| bad("Invalid jump"))?;
                let dest = Destination {
                    user: d["user"].as_str().map(str::to_string),
                    host: h.into(),
                };
                let port = j["port"].as_u64().ok_or_else(|| bad("Invalid jump port"))?;
                chain.push(if j["explicit_port"].as_bool() == Some(true) {
                    format!("{}:{port}", render(&dest))
                } else {
                    render(&dest)
                })
            }
            args.extend([
                "-J".into(),
                if chain.is_empty() {
                    "none".into()
                } else {
                    chain.join(",")
                },
            ])
        }
        if let Some(b) = v["identities_only"].as_bool() {
            args.extend([
                "-o".into(),
                format!("IdentitiesOnly={}", if b { "yes" } else { "no" }),
            ])
        }
        if let Some(s) = v["address_family"].as_str() {
            args.extend(["-o".into(), format!("AddressFamily={s}")])
        }
        let command = args
            .iter()
            .map(|s| format!("'{}'", s.replace('\'', "'\\''")))
            .collect::<Vec<_>>()
            .join(" ");
        let p = Self::parse(
            &command,
            v["root"].as_str().ok_or_else(|| bad("Missing root"))?,
        )?;
        if serde_json::to_value(&p).map_err(|_| bad("Invalid profile"))? != v {
            return Err(bad("Noncanonical or unknown profile fields"));
        }
        Ok(p)
    }
}
fn render(d: &Destination) -> String {
    format!(
        "{}{}",
        d.user.as_ref().map(|u| format!("{u}@")).unwrap_or_default(),
        if d.host.contains(':') {
            format!("[{}]", d.host)
        } else {
            d.host.clone()
        }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn normalizes_reference_syntax() {
        let p = Profile::parse(
            "ssh -i '~/my key' root@example.test -p2222 -J jump -o IdentitiesOnly=yes",
            "/a//./b/",
        )
        .unwrap();
        assert_eq!(p.root(), "/a/b");
        assert_eq!(p.port(), 2222);
        assert_eq!(p.identities(), ["~/my key"]);
        assert_eq!(p.jumps()[0].port, 22);
        assert_eq!(p.destination().user.as_deref(), Some("root"));
    }
    #[test]
    fn command_roundtrip() {
        let p = Profile::parse("ssh -i \"/a/b'c key\" u@host -J u@[::1]:22", "/输出 a").unwrap();
        assert_eq!(Profile::parse(&p.command(), p.root()).unwrap(), p);
    }
    #[test]
    fn inherited_alias_options_are_preserved() {
        let p = Profile::parse("ssh alias -oHostName=example.test -J none", "/").unwrap();
        assert_eq!(p.destination().host, "alias");
        assert_eq!(p.explicit_port(), None);
        assert!(!p.argv().iter().any(|v| v == "-p"));
        assert!(p.argv().contains(&"HostName=example.test".into()));
        assert!(p.argv().contains(&"none".into()));
        assert_eq!(Profile::parse(&p.command(), "/").unwrap(), p);
    }
    #[test]
    fn safe_option_equivalence_and_rejection() {
        assert_eq!(
            Profile::parse(
                "ssh -o Port=2222 -o User=u -o IdentityFile='/a b' -o ProxyJump=j host",
                "/"
            )
            .unwrap(),
            Profile::parse("ssh -p2222 -lu -i '/a b' -Jj host", "/").unwrap()
        );
        for option in [
            "Port=no",
            "User=a@b",
            "HostName=-evil",
            "IdentitiesOnly=maybe",
            "AddressFamily=bad",
            "IdentityFile=%h",
            "ProxyJump=j,",
            "StrictHostKeyChecking=no",
        ] {
            assert!(Profile::parse(&format!("ssh -o '{option}' host"), "/").is_err());
        }
    }
    #[cfg(all(target_os = "linux", feature = "local"))]
    #[test]
    fn unicode_uri_and_profile_isolation() {
        let a = Profile::parse("ssh -i /key1 host", "/输出 a/#x").unwrap();
        let b = Profile::parse("ssh -i /key2 host", "/输出 a/#x").unwrap();
        assert_ne!(a.alias(), b.alias());
        assert!(a.root_uri().ends_with("/%E8%BE%93%E5%87%BA%20a/%23x"));
        assert_eq!(Profile::from_json(&a.to_json()).unwrap(), a);
        let mut v: serde_json::Value = serde_json::from_str(&a.to_json()).unwrap();
        v["password"] = serde_json::json!("forbidden");
        assert!(Profile::from_json(&v.to_string()).is_err());
    }
    #[test]
    fn rejects_execution() {
        for s in [
            "ssh host rm -rf /",
            "ssh -o ProxyCommand=id host",
            "ssh -oLocalCommand=id host",
            "ssh host;id",
            "ssh -F /tmp/config host",
            "ssh -L 1:host:2 host",
            "echo hi",
            "ssh -p99999 host",
            "ssh -p0 host",
            "ssh -o '' host",
            "ssh -i host",
            "ssh 'unterminated",
            "ssh -l 'x\ny' host",
            "ssh -J 'jump;id' host",
            "ssh -o Port=0 host",
        ] {
            assert!(Profile::parse(s, "/root").is_err(), "{s}")
        }
    }
    #[test]
    fn ipv6_jump() {
        let p = Profile::parse("ssh u@[::1] -J 'a@[::2]:2200,b@jump:2222'", "/").unwrap();
        assert_eq!(p.jumps()[0].port, 2200);
        assert_eq!(p.argv().last().unwrap(), "::1");
    }
    #[cfg(all(target_os = "linux", feature = "local"))]
    #[test]
    fn canonical_roundtrip() {
        let p = Profile::parse("ssh -p22 -i '/x/a b' -J u@jump:22 host", "/a").unwrap();
        assert_eq!(Profile::from_json(&p.to_json()).unwrap(), p);
        assert!(Profile::is_alias(&p.alias()));
        assert!(p.alias().split('.').next().unwrap().len() <= 63);
        assert!(!Profile::is_alias("jwm-abcd.invalid"));
        assert!(p.root_uri().starts_with("sftp://jwm-"));
        assert_eq!(
            p.alias(),
            Profile::parse("ssh host -p22 -i '/x/a b' -J u@jump:22", "/a/")
                .unwrap()
                .alias()
        );
        assert!(Profile::from_json(&p.to_json().replace("\"port\":22", "\"port\":0")).is_err());
    }
}
