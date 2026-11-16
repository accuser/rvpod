//! The allow-list: which names, on which ports, a guest may reach.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// One line of the allow-list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    /// An exact name (`pypi.org`), or a suffix rule that starts with a dot
    /// (`.example.com`): it matches any name below `example.com`, such as
    /// `a.example.com` and `a.b.example.com`, and never `example.com` itself
    /// or `notexample.com`.
    pub pattern: String,
    pub ports: Vec<u16>,
}

/// The allow-list. Production's comes from [`Policy::production`]; a test adds
/// a name of its own with [`Policy::with_rule`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    rules: Vec<Rule>,
}

/// The allow-list text, which the Worker's tests check its own copy against.
pub const ALLOWLIST: &str = include_str!("../allowlist.txt");

/// Why a rule line could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError(pub String);

impl Policy {
    /// The rules in `allowlist.txt`.
    ///
    /// # Panics
    /// If the file is malformed, which a test rules out.
    #[must_use]
    pub fn production() -> Self {
        Self::parse(ALLOWLIST).expect("allowlist.txt is well formed")
    }

    /// A policy that allows nothing.
    #[must_use]
    pub const fn empty() -> Self {
        Self { rules: Vec::new() }
    }

    /// Reads rules, one per line: a pattern and a comma-separated list of
    /// ports. Blank lines and lines starting with `#` are skipped.
    ///
    /// # Errors
    /// [`ParseError`] for a line that is not a valid, canonical pattern with
    /// at least one port.
    pub fn parse(text: &str) -> Result<Self, ParseError> {
        let mut rules = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut fields = line.split_whitespace();
            let (Some(pattern), Some(ports), None) = (fields.next(), fields.next(), fields.next())
            else {
                return Err(ParseError(line.to_string()));
            };
            let name = pattern.strip_prefix('.').unwrap_or(pattern);
            if canonical_name(name).is_none() {
                return Err(ParseError(line.to_string()));
            }
            let ports = ports
                .split(',')
                .map(|p| p.parse::<u16>().ok().filter(|&p| p != 0))
                .collect::<Option<Vec<u16>>>()
                .ok_or_else(|| ParseError(line.to_string()))?;
            rules.push(Rule {
                pattern: pattern.to_string(),
                ports,
            });
        }
        Ok(Self { rules })
    }

    /// This policy and a rule for `name` (or `.suffix`) on `ports`.
    #[must_use]
    pub fn with_rule(mut self, pattern: &str, ports: &[u16]) -> Self {
        self.rules.push(Rule {
            pattern: pattern.to_string(),
            ports: ports.to_vec(),
        });
        self
    }

    /// The rules, in order.
    #[must_use]
    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }

    /// Whether `name` is a name a rule covers, on any port. `name` must be in
    /// canonical form (see [`canonical_name`]); anything else is refused, as
    /// is anything that is an IP address.
    #[must_use]
    pub fn allows_name(&self, name: &str) -> bool {
        canonical_name(name).is_some() && self.rules.iter().any(|rule| matches(rule, name))
    }

    /// Whether a connection to `name` on `port` is allowed.
    #[must_use]
    pub fn allows(&self, name: &str, port: u16) -> bool {
        canonical_name(name).is_some()
            && self
                .rules
                .iter()
                .any(|rule| matches(rule, name) && rule.ports.contains(&port))
    }

    /// The exact names the rules list (not suffix rules), for a host that
    /// wants to know them in advance.
    pub fn exact_names(&self) -> impl Iterator<Item = &str> {
        self.rules
            .iter()
            .map(|r| r.pattern.as_str())
            .filter(|p| !p.starts_with('.'))
    }
}

fn matches(rule: &Rule, name: &str) -> bool {
    match rule.pattern.strip_prefix('.') {
        None => rule.pattern == name,
        // A suffix rule matches names *below* the suffix: `name` must end in
        // ".suffix", so the label boundary is checked and the bare suffix
        // does not match.
        Some(suffix) => {
            name.len() > suffix.len() + 1
                && name.ends_with(suffix)
                && name.as_bytes()[name.len() - suffix.len() - 1] == b'.'
        }
    }
}

/// `name` if it is a hostname in the one canonical spelling relays accept:
/// ASCII lower case letters, digits and hyphens in labels of 1 to 63
/// characters that neither start nor end with a hyphen, separated by single
/// dots, at most 253 characters in all, with no trailing dot, at least two
/// labels, and a last label that is not all digits (so no dotted-quad or other
/// numeric address, in any notation, is a name). Anything else is `None`.
#[must_use]
pub fn canonical_name(name: &str) -> Option<&str> {
    if name.is_empty() || name.len() > 253 {
        return None;
    }
    let mut labels = 0;
    let mut last = "";
    for label in name.split('.') {
        let bytes = label.as_bytes();
        if bytes.is_empty()
            || bytes.len() > 63
            || bytes[0] == b'-'
            || bytes[bytes.len() - 1] == b'-'
            || !bytes
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        {
            return None;
        }
        labels += 1;
        last = label;
    }
    // `0x7f.1`, `127.1` and `2130706433` are addresses to some resolvers: a
    // top-level label that is all digits, or a hexadecimal number, is never
    // a real top-level domain.
    let numeric = last.bytes().all(|b| b.is_ascii_digit())
        || (last.starts_with("0x") && last[2..].bytes().all(|b| b.is_ascii_hexdigit()));
    (labels >= 2 && !numeric).then_some(name)
}
