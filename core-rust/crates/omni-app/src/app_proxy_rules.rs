//! The local proxy's rules on A (docs/decisions/proxy-rules-on-the-client.md, stage 3d): an ordered
//! list, the first enabled rule that matches decides («Через друга», «Напрямую», «Блокировать»), and
//! «Всё остальное» decides the rest. Also the one classification of «is this host string an address,
//! and which one» that both sides of the proxy use. Pure, no I/O: a name is never resolved to decide.
//!
//! A rule's lines fall into groups (docs/decisions/proxy-full.md), as the fields of a common proxy
//! route rule do: the destination (a name, `.suffix`, `keyword:`, an address or a network), `port:`,
//! `process:` and `network:`. Lines of one group are alternatives; every group the rule has must
//! match. So `network:udp` + `port:443` is «QUIC», and `process:` + a suffix is «this program to
//! these sites».

use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::IpAddr;
use std::sync::Arc;

use ipnet::{IpNet, Ipv4Net, Ipv6Net};
pub use omni_storage::{ProxyRule, ProxyRuleAction, ProxyRules};
use serde::{Deserialize, Serialize};

use crate::app_exit_proxy::ExitTarget;

/// At most this many rules.
pub const MAX_RULES: usize = 200;
/// At most this many lines in one rule.
pub const MAX_LINES_PER_RULE: usize = 10_000;
/// At most this many lines in all rules together.
pub const MAX_LINES: usize = 50_000;
/// The longest line (the longest DNS name).
pub const MAX_LINE_CHARS: usize = 253;
/// The longest rule name.
pub const MAX_NAME_CHARS: usize = 100;

/// What a new profile starts with: the local network goes «Напрямую» (the friend's exit refuses
/// non-public addresses anyway), everything else «Через друга».
pub fn default_proxy_rules() -> ProxyRules {
    let lan = [
        "10.0.0.0/8",
        "172.16.0.0/12",
        "192.168.0.0/16",
        "169.254.0.0/16",
        "127.0.0.0/8",
        "::1/128",
        "fc00::/7",
        "fe80::/10",
        "localhost",
        ".local",
    ];
    ProxyRules {
        rules: vec![ProxyRule {
            enabled: true,
            name: Some("Локальная сеть".to_string()),
            entries: lan.iter().map(|line| (*line).to_string()).collect(),
            action: ProxyRuleAction::Direct,
        }],
        otherwise: ProxyRuleAction::ViaFriend,
    }
}

/// One refused piece of a rule list, where the editor shows it: the rule (from 0), and the line in it
/// (from 0) or `None` for the rule itself or the list as a whole (`rule_index` `None`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyRuleError {
    pub rule_index: Option<usize>,
    pub line_index: Option<usize>,
    pub message: String,
}

/// What «Проверить назначение» answers: the rule that decides (its place and name) or `None` for
/// «Всё остальное», and the action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyDestinationCheck {
    pub rule_index: Option<usize>,
    pub rule_name: Option<String>,
    pub action: ProxyRuleAction,
}

/// TCP or UDP: what `network:` looks at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyNetwork {
    #[default]
    Tcp,
    Udp,
}

/// What a rule sees of a connection besides its destination: the destination port (`None` — not
/// known, a check without one), TCP or UDP, and the program that opened it (its file name in lower
/// case without `.exe`; `None` — not known).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RuleContext {
    pub(crate) port: Option<u16>,
    pub(crate) network: ProxyNetwork,
    pub(crate) process: Option<String>,
}

impl RuleContext {
    pub(crate) fn new(port: u16, network: ProxyNetwork, process: Option<&str>) -> Self {
        Self { port: Some(port), network, process: process.map(process_key) }
    }
}

/// A program as rules compare it: the file name without its folder and `.exe`, in lower case.
pub(crate) fn process_key(name: &str) -> String {
    let file = name.trim().rsplit(['\\', '/']).next().unwrap_or_default().to_lowercase();
    file.strip_suffix(".exe").map(str::to_string).unwrap_or(file)
}

/// A geoip list: its networks as sorted, merged ranges, looked up by binary search (a country is
/// tens of thousands of networks, and UDP decides every datagram).
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct IpRanges {
    v4: Vec<(u32, u32)>,
    v6: Vec<(u128, u128)>,
}

impl IpRanges {
    pub(crate) fn from_nets(nets: impl IntoIterator<Item = IpNet>) -> Self {
        let (mut v4, mut v6) = (Vec::new(), Vec::new());
        for net in nets {
            match net {
                IpNet::V4(net) => v4.push((u32::from(net.network()), u32::from(net.broadcast()))),
                IpNet::V6(net) => v6.push((u128::from(net.network()), u128::from(net.broadcast()))),
            }
        }
        Self { v4: merged(v4), v6: merged(v6) }
    }

    pub(crate) fn contains(&self, ip: IpAddr) -> bool {
        match normalize_ip(ip) {
            IpAddr::V4(ip) => in_ranges(&self.v4, u32::from(ip)),
            IpAddr::V6(ip) => in_ranges(&self.v6, u128::from(ip)),
        }
    }

    /// Ranges after merging.
    pub(crate) fn len(&self) -> usize {
        self.v4.len() + self.v6.len()
    }
}

fn merged<T: Ord + Copy + num_like::Successor>(mut ranges: Vec<(T, T)>) -> Vec<(T, T)> {
    ranges.sort_unstable();
    let mut out: Vec<(T, T)> = Vec::with_capacity(ranges.len());
    for (low, high) in ranges {
        match out.last_mut() {
            Some(last) if low <= last.1.successor() => last.1 = last.1.max(high),
            _ => out.push((low, high)),
        }
    }
    out
}

fn in_ranges<T: Ord + Copy>(ranges: &[(T, T)], value: T) -> bool {
    let at = ranges.partition_point(|(low, _)| *low <= value);
    at > 0 && value <= ranges[at - 1].1
}

mod num_like {
    /// The next value, saturating (so `[a, b]` and `[b + 1, c]` merge).
    pub(super) trait Successor {
        fn successor(self) -> Self;
    }
    impl Successor for u32 {
        fn successor(self) -> Self {
            self.saturating_add(1)
        }
    }
    impl Successor for u128 {
        fn successor(self) -> Self {
            self.saturating_add(1)
        }
    }
}

/// A geosite list: exact names and names with everything under them.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SiteList {
    exact: HashSet<String>,
    suffixes: HashSet<String>,
}

impl SiteList {
    fn matches(&self, name: &str) -> bool {
        self.exact.contains(name) || name_suffixes(name).any(|suffix| self.suffixes.contains(suffix))
    }

    pub(crate) fn len(&self) -> usize {
        self.exact.len() + self.suffixes.len()
    }
}

/// A geoip list file (MetaCubeX/meta-rules-dat `geo/geoip/<code>.list`): a network per line. Lines that
/// do not parse are skipped.
pub(crate) fn parse_geoip_list(text: &str) -> IpRanges {
    IpRanges::from_nets(text.lines().filter_map(|line| {
        let line = line.trim();
        line.parse::<IpNet>().ok().or_else(|| line.parse::<IpAddr>().ok().map(net_of)).and_then(|net| normalize_net(net).ok())
    }))
}

/// A geosite list file (`geo/geosite/<category>.list`): a name per line, `+.name` for the name and
/// everything under it. Lines that do not parse (comments, other syntaxes) are skipped.
pub(crate) fn parse_geosite_list(text: &str) -> SiteList {
    let mut list = SiteList::default();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#')) {
        if let Some(suffix) = line.strip_prefix("+.").or_else(|| line.strip_prefix("*.")).or_else(|| line.strip_prefix('.')) {
            if let Ok(name) = normalize_domain(suffix) {
                list.suffixes.insert(name);
            }
        } else if let Ok(name) = normalize_domain(line) {
            list.exact.insert(name);
        }
    }
    list
}

/// geoip or geosite.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GeoKind {
    Ip,
    Site,
}

/// The geo lists at hand, by code (a missing one makes its lines match nothing).
#[derive(Debug, Default, Clone)]
pub(crate) struct GeoLists {
    pub(crate) ip: HashMap<String, Arc<IpRanges>>,
    pub(crate) site: HashMap<String, Arc<SiteList>>,
}

/// Every geo list a rule list names (enabled rules or not: switching one on must find its list ready).
pub fn geo_lists_named(rules: &ProxyRules) -> BTreeSet<(GeoKind, String)> {
    rules
        .rules
        .iter()
        .flat_map(|rule| rule.entries.iter())
        .filter_map(|line| match parse_line(line) {
            Ok(Line::GeoIp(code)) => Some((GeoKind::Ip, code)),
            Ok(Line::GeoSite(code)) => Some((GeoKind::Site, code)),
            _ => None,
        })
        .collect()
}

/// One line as a rule matches it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Line {
    Exact(String),
    Suffix(String),
    Keyword(String),
    GeoIp(String),
    GeoSite(String),
    Net(IpNet),
    Process(String),
    Ports(u16, u16),
    Network(ProxyNetwork),
}

#[derive(Debug, Clone)]
struct CompiledRule {
    /// Its place in the list (what the editor and the log show).
    index: usize,
    exact: HashSet<String>,
    suffixes: HashSet<String>,
    keywords: Vec<String>,
    nets: Vec<IpNet>,
    geoips: Vec<Arc<IpRanges>>,
    geosites: Vec<Arc<SiteList>>,
    /// geo lines whose list is not at hand: they count as destination lines that match nothing.
    missing_geo: usize,
    processes: HashSet<String>,
    ports: Vec<(u16, u16)>,
    networks: Vec<ProxyNetwork>,
    action: ProxyRuleAction,
}

impl CompiledRule {
    fn has_destination(&self) -> bool {
        !(self.exact.is_empty()
            && self.suffixes.is_empty()
            && self.keywords.is_empty()
            && self.nets.is_empty()
            && self.geoips.is_empty()
            && self.geosites.is_empty()
            && self.missing_geo == 0)
    }

    fn is_empty(&self) -> bool {
        !self.has_destination() && self.processes.is_empty() && self.ports.is_empty() && self.networks.is_empty()
    }

    fn matches(&self, target: &ExitTarget, context: &RuleContext) -> bool {
        if self.is_empty() || !self.matches_besides_destination(context) {
            return false;
        }
        !self.has_destination()
            || match target {
                ExitTarget::Name(name) => {
                    self.exact.contains(name)
                        || name_suffixes(name).any(|suffix| self.suffixes.contains(suffix))
                        || self.keywords.iter().any(|keyword| name.contains(keyword.as_str()))
                        || self.geosites.iter().any(|list| list.matches(name))
                }
                ExitTarget::Address(ip) => self.matches_ip(*ip),
            }
    }

    /// The port, program and network groups (each matches when the rule has none of it).
    fn matches_besides_destination(&self, context: &RuleContext) -> bool {
        (self.ports.is_empty() || context.port.is_some_and(|port| self.ports.iter().any(|(low, high)| (*low..=*high).contains(&port))))
            && (self.processes.is_empty() || context.process.as_ref().is_some_and(|process| self.processes.contains(process)))
            && (self.networks.is_empty() || self.networks.contains(&context.network))
    }

    fn matches_ip(&self, ip: IpAddr) -> bool {
        let ip = normalize_ip(ip);
        self.nets.iter().any(|net| net.contains(&ip)) || self.geoips.iter().any(|list| list.contains(ip))
    }
}

/// A checked rule list, ready to decide (the enabled rules only).
#[derive(Debug, Clone)]
pub(crate) struct CompiledRules {
    rules: Vec<CompiledRule>,
    otherwise: ProxyRuleAction,
}

/// Which rule decided (`None` — «Всё остальное») and what it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RuleDecision {
    pub rule_index: Option<usize>,
    pub action: ProxyRuleAction,
}

impl CompiledRules {
    /// No rules: `action` for everything.
    pub(crate) fn everything(action: ProxyRuleAction) -> Self {
        Self { rules: Vec::new(), otherwise: action }
    }

    /// The first enabled rule that matches decides; a name is matched only by names, suffixes and
    /// keywords, an address only by addresses and CIDR.
    pub(crate) fn decide(&self, target: &ExitTarget, context: &RuleContext) -> RuleDecision {
        self.rules
            .iter()
            .find(|rule| rule.matches(target, context))
            .map(|rule| RuleDecision { rule_index: Some(rule.index), action: rule.action })
            .unwrap_or(RuleDecision { rule_index: None, action: self.otherwise })
    }

    /// Whether an address a «Напрямую» name resolved to is blocked by an address line of a
    /// «Блокировать» rule standing before the rule that chose «Напрямую» (all of them for «Всё
    /// остальное»), whose other groups match this connection.
    pub(crate) fn blocks_resolved(&self, decided_by: Option<usize>, ip: IpAddr, context: &RuleContext) -> bool {
        self.rules
            .iter()
            .take_while(|rule| decided_by.is_none_or(|index| rule.index < index))
            .any(|rule| rule.action == ProxyRuleAction::Block && rule.matches_ip(ip) && rule.matches_besides_destination(context))
    }

    /// Whether any rule looks at the program: only then is the program of a connection looked up.
    pub(crate) fn needs_process(&self) -> bool {
        self.rules.iter().any(|rule| !rule.processes.is_empty())
    }
}

/// Every refused line and rule of `rules`, with its place; empty — the list can be saved.
pub fn validate_proxy_rules(rules: &ProxyRules) -> Vec<ProxyRuleError> {
    match compile(rules) {
        Ok(_) => Vec::new(),
        Err(errors) => errors,
    }
}

/// Check and compile a list without geo lists (their lines match nothing); every error is returned at
/// once, with its place.
pub(crate) fn compile(rules: &ProxyRules) -> Result<CompiledRules, Vec<ProxyRuleError>> {
    compile_with(rules, &GeoLists::default())
}

/// Check and compile a list with the geo lists at hand.
pub(crate) fn compile_with(rules: &ProxyRules, lists: &GeoLists) -> Result<CompiledRules, Vec<ProxyRuleError>> {
    let mut errors = Vec::new();
    if rules.rules.len() > MAX_RULES {
        errors.push(ProxyRuleError { rule_index: None, line_index: None, message: format!("more than {MAX_RULES} rules") });
    }
    let total: usize = rules.rules.iter().map(|rule| rule.entries.len()).sum();
    if total > MAX_LINES {
        errors.push(ProxyRuleError { rule_index: None, line_index: None, message: format!("more than {MAX_LINES} lines in all") });
    }
    let mut compiled = Vec::new();
    for (index, rule) in rules.rules.iter().enumerate() {
        if rule.name.as_ref().is_some_and(|name| name.chars().count() > MAX_NAME_CHARS) {
            errors.push(ProxyRuleError { rule_index: Some(index), line_index: None, message: format!("a name longer than {MAX_NAME_CHARS}") });
        }
        if rule.entries.len() > MAX_LINES_PER_RULE {
            errors.push(ProxyRuleError {
                rule_index: Some(index),
                line_index: None,
                message: format!("more than {MAX_LINES_PER_RULE} lines"),
            });
            continue;
        }
        let mut built = CompiledRule {
            index,
            exact: HashSet::new(),
            suffixes: HashSet::new(),
            keywords: Vec::new(),
            nets: Vec::new(),
            geoips: Vec::new(),
            geosites: Vec::new(),
            missing_geo: 0,
            processes: HashSet::new(),
            ports: Vec::new(),
            networks: Vec::new(),
            action: rule.action,
        };
        for (line_index, raw) in rule.entries.iter().enumerate() {
            if raw.trim().is_empty() {
                continue;
            }
            match parse_line(raw) {
                Ok(Line::Exact(name)) => {
                    built.exact.insert(name);
                }
                Ok(Line::Suffix(name)) => {
                    built.suffixes.insert(name);
                }
                Ok(Line::Keyword(keyword)) => built.keywords.push(keyword),
                Ok(Line::GeoIp(code)) => match lists.ip.get(&code) {
                    Some(list) => built.geoips.push(Arc::clone(list)),
                    None => built.missing_geo += 1,
                },
                Ok(Line::GeoSite(code)) => match lists.site.get(&code) {
                    Some(list) => built.geosites.push(Arc::clone(list)),
                    None => built.missing_geo += 1,
                },
                Ok(Line::Net(net)) => built.nets.push(net),
                Ok(Line::Process(process)) => {
                    built.processes.insert(process);
                }
                Ok(Line::Ports(low, high)) => built.ports.push((low, high)),
                Ok(Line::Network(network)) => {
                    if !built.networks.contains(&network) {
                        built.networks.push(network);
                    }
                }
                Err(message) => errors.push(ProxyRuleError { rule_index: Some(index), line_index: Some(line_index), message }),
            }
        }
        if rule.enabled {
            compiled.push(built);
        }
    }
    if errors.is_empty() {
        Ok(CompiledRules { rules: compiled, otherwise: rules.otherwise })
    } else {
        Err(errors)
    }
}

/// «Проверить назначение» on a list: `host`, `host:port`, `ip`, `[v6]:port`, for TCP or UDP and,
/// if given, a program. No network, no DNS.
pub fn check_proxy_destination(
    rules: &ProxyRules,
    destination: &str,
    network: ProxyNetwork,
    process: Option<&str>,
) -> Result<ProxyDestinationCheck, String> {
    let (target, port) = parse_destination_and_port(destination)?;
    let compiled = compile(rules).map_err(|errors| format!("the rules have {} errors", errors.len()))?;
    let context = RuleContext {
        port,
        network,
        process: process.map(str::trim).filter(|process| !process.is_empty()).map(process_key),
    };
    let decision = compiled.decide(&target, &context);
    Ok(ProxyDestinationCheck {
        rule_index: decision.rule_index,
        rule_name: decision.rule_index.and_then(|index| rules.rules[index].name.clone()),
        action: decision.action,
    })
}

/// A destination written in one line, without its port.
#[cfg(test)]
pub(crate) fn parse_destination(text: &str) -> Result<ExitTarget, String> {
    parse_destination_and_port(text).map(|(target, _)| target)
}

/// A destination written in one line, and its port if it has one.
pub(crate) fn parse_destination_and_port(text: &str) -> Result<(ExitTarget, Option<u16>), String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("empty destination".to_string());
    }
    if let Some(ip) = numeric_host(text) {
        return Ok((ExitTarget::Address(ip), None));
    }
    if let Some(rest) = text.strip_prefix('[') {
        let (host, port) = rest.split_once("]:").ok_or_else(|| "not an [address]:port".to_string())?;
        let port = port.parse::<u16>().map_err(|_| "not a port".to_string())?;
        return numeric_host(host).map(|ip| (ExitTarget::Address(ip), Some(port))).ok_or_else(|| "not an address".to_string());
    }
    let (host, port) = match text.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()) => {
            (host, Some(port.parse::<u16>().map_err(|_| "not a port".to_string())?))
        }
        _ => (text, None),
    };
    if let Some(ip) = numeric_host(host) {
        return Ok((ExitTarget::Address(ip), port));
    }
    Ok((ExitTarget::Name(normalize_domain(host)?), port))
}

/// The kinds a line can name before a colon (`process:chrome.exe`). The prefix is matched without
/// regard to case; a line without a known prefix is a name, a suffix, an address or a network.
const LINE_KINDS: [&str; 11] = ["domain", "full", "suffix", "keyword", "ip", "cidr", "process", "port", "network", "geoip", "geosite"];

/// A geo list's code as the lists name their files: `ru`, `category-ads-all`, `google@cn`.
fn geo_code(value: &str) -> Result<String, String> {
    let code = value.trim().to_ascii_lowercase();
    let fits = !code.is_empty()
        && code.len() <= 64
        && code.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'@' | b'!'))
        && !code.starts_with('.');
    fits.then_some(code).ok_or_else(|| "not a valid list code".to_string())
}

/// `files.example` (exact), `.example` / `*.example` (the name and every name under it), an address,
/// or a CIDR. An address in any numeric form is an address. With a kind: `domain:` (exact), `suffix:`,
/// `keyword:` (a part of the name), `ip:`, `process:` (a program's file name), `port:` (one or
/// `low-high`), `network:tcp|udp`.
fn parse_line(raw: &str) -> Result<Line, String> {
    let line = raw.trim();
    if line.chars().count() > MAX_LINE_CHARS {
        return Err(format!("longer than {MAX_LINE_CHARS}"));
    }
    if let Some((kind, value)) = line.split_once(':') {
        let kind = kind.trim().to_ascii_lowercase();
        if LINE_KINDS.contains(&kind.as_str()) {
            return parse_kind_line(&kind, value.trim());
        }
    }
    if let Some(suffix) = line.strip_prefix("*.").or_else(|| line.strip_prefix('.')) {
        return Ok(Line::Suffix(normalize_domain(suffix)?));
    }
    if let Some(ip) = numeric_host(line) {
        return Ok(Line::Net(net_of(normalize_ip(ip))));
    }
    if let Ok(net) = line.parse::<IpNet>() {
        return normalize_net(net).map(Line::Net);
    }
    Ok(Line::Exact(normalize_domain(line)?))
}

fn net_of(ip: IpAddr) -> IpNet {
    match ip {
        IpAddr::V4(v4) => IpNet::V4(Ipv4Net::from(v4)),
        IpAddr::V6(v6) => IpNet::V6(Ipv6Net::from(v6)),
    }
}

/// An IPv6 network inside a range that carries IPv4 (mapped `::ffff:0:0/96`, NAT64 `64:ff9b::/96`,
/// IPv4-compatible `::/96`, 6to4 `2002::/16`) is the IPv4 network it stands for: a destination there is
/// checked as its IPv4 ([`normalize_ip`]), so the line must be too. A network that cuts across the
/// IPv4 bits has no IPv4 form and is refused. Host bits are cleared.
fn normalize_net(net: IpNet) -> Result<IpNet, String> {
    let IpNet::V6(v6) = net else {
        return Ok(net.trunc());
    };
    let v6 = v6.trunc();
    let bits = u128::from(v6.addr());
    let prefix = v6.prefix_len();
    // (range start, range prefix, where the IPv4 starts, counted from the top bit)
    let ranges: [(u128, u8, u8); 4] = [
        (0x0000_0000_0000_0000_0000_ffff_0000_0000, 96, 96),
        (0x0064_ff9b_0000_0000_0000_0000_0000_0000, 96, 96),
        (0, 96, 96),
        (0x2002_0000_0000_0000_0000_0000_0000_0000, 16, 16),
    ];
    for (start, range_prefix, v4_at) in ranges {
        let range_mask = u128::MAX << (128 - u32::from(range_prefix));
        if prefix < range_prefix || bits & range_mask != start {
            continue;
        }
        // `::` and `::1` are themselves, not IPv4-compatible addresses (as in `normalize_ip`).
        if start == 0 && prefix == 128 && (v6.addr().is_unspecified() || v6.addr().is_loopback()) {
            return Ok(IpNet::V6(v6));
        }
        if prefix > v4_at + 32 {
            return Err("write this network in its IPv4 form".to_string());
        }
        let v4 = std::net::Ipv4Addr::from(((bits >> (96 - u32::from(v4_at))) & 0xffff_ffff) as u32);
        let v4_prefix = (prefix - v4_at).min(32);
        return Ipv4Net::new(v4, v4_prefix).map(|v4| IpNet::V4(v4.trunc())).map_err(|_| "not a valid network".to_string());
    }
    Ok(IpNet::V6(v6))
}

/// A line with its kind named (see [`LINE_KINDS`]).
fn parse_kind_line(kind: &str, value: &str) -> Result<Line, String> {
    match kind {
        "domain" | "full" => Ok(Line::Exact(normalize_domain(value)?)),
        "suffix" => Ok(Line::Suffix(normalize_domain(value.strip_prefix("*.").or_else(|| value.strip_prefix('.')).unwrap_or(value))?)),
        "keyword" => {
            let keyword = value.to_lowercase();
            if keyword.is_empty() || keyword.contains(char::is_whitespace) {
                return Err("not a valid keyword".to_string());
            }
            Ok(Line::Keyword(idna::domain_to_ascii(&keyword).unwrap_or(keyword)))
        }
        "ip" | "cidr" => match parse_line(value)? {
            line @ Line::Net(_) => Ok(line),
            _ => Err("not a valid network".to_string()),
        },
        "process" => {
            let process = process_key(value);
            if process.is_empty() || process.contains(['<', '>', ':', '"', '|', '?', '*']) {
                return Err("not a valid program".to_string());
            }
            Ok(Line::Process(process))
        }
        "port" => {
            let parse = |text: &str| text.trim().parse::<u16>().ok().filter(|port| *port != 0);
            let (low, high) = match value.split_once('-') {
                Some((low, high)) => (parse(low), parse(high)),
                None => (parse(value), parse(value)),
            };
            match (low, high) {
                (Some(low), Some(high)) if low <= high => Ok(Line::Ports(low, high)),
                _ => Err("not a valid port".to_string()),
            }
        }
        "geoip" => geo_code(value).map(Line::GeoIp),
        "geosite" => geo_code(value).map(Line::GeoSite),
        "network" => match value.to_ascii_lowercase().as_str() {
            "tcp" => Ok(Line::Network(ProxyNetwork::Tcp)),
            "udp" => Ok(Line::Network(ProxyNetwork::Udp)),
            _ => Err("not tcp or udp".to_string()),
        },
        _ => Err("not a valid name".to_string()),
    }
}

/// A name as a rule keeps it and a destination is compared: IDNA to ASCII, lower case, no trailing dot.
fn normalize_domain(raw: &str) -> Result<String, String> {
    let without_dot = raw.trim().strip_suffix('.').unwrap_or(raw.trim());
    let ascii = idna::domain_to_ascii(without_dot).map_err(|_| "not a valid name".to_string())?;
    crate::app_exit_proxy::normalize_name(&ascii).ok_or_else(|| "not a valid name".to_string())
}

/// `a.b.example`, `b.example`, `example`: the name and each name it ends with, on label boundaries.
fn name_suffixes(name: &str) -> impl Iterator<Item = &str> {
    std::iter::once(name).chain(name.match_indices('.').map(move |(at, _)| &name[at + 1..]))
}

/// The IP a check sees: an IPv4 address embedded in IPv6 (mapped, NAT64, 6to4, IPv4-compatible) is
/// that IPv4, so the IPv4 checks apply to it.
pub(crate) fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => embedded_ipv4(&v6).map_or(IpAddr::V6(v6), IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

/// The IPv4 address an IPv6 address carries, for the forms a resolver or NAT gateway maps to IPv4:
/// `::ffff:0:0/96` (IPv4-mapped), `64:ff9b::/96` (NAT64), `2002::/16` (6to4) and `::/96`
/// (IPv4-compatible).
fn embedded_ipv4(ip: &std::net::Ipv6Addr) -> Option<std::net::Ipv4Addr> {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return Some(mapped);
    }
    let octets = ip.octets();
    let last = std::net::Ipv4Addr::new(octets[12], octets[13], octets[14], octets[15]);
    // `::` and `::1` are the unspecified and loopback addresses, not IPv4-compatible ones.
    if octets[..12].iter().all(|byte| *byte == 0) && !ip.is_unspecified() && !ip.is_loopback() {
        return Some(last);
    }
    if octets[..4] == [0x00, 0x64, 0xff, 0x9b] && octets[4..12].iter().all(|byte| *byte == 0) {
        return Some(last);
    }
    if octets[0] == 0x20 && octets[1] == 0x02 {
        return Some(std::net::Ipv4Addr::new(octets[2], octets[3], octets[4], octets[5]));
    }
    None
}

/// The address a host string is, if it is one in any form a resolver reads numerically:
/// `203.0.113.7`, `3405803783`, `0xcb.0x0.0x71.0x7`, `0313.0.0161.07`, `203.7`, bracketed or bare
/// IPv6, and an IPv6 literal with a zone id. `None` — the string is not an address.
pub(crate) fn numeric_host(host: &str) -> Option<IpAddr> {
    let host = host.trim();
    let (host, bracketed) = match host.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
        Some(inner) => (inner, true),
        None => (host, false),
    };
    let (address, zoned) = match host.split_once('%') {
        Some((address, zone)) if !zone.is_empty() => (address, true),
        Some(_) => return None,
        None => (host, false),
    };
    // An IPv6 literal may carry a trailing dot? Only a name form does, and a name form is IPv4-like.
    let address = if !zoned && !address.contains(':') { address.strip_suffix('.').unwrap_or(address) } else { address };
    if let Ok(ip) = address.parse::<IpAddr>() {
        return Some(normalize_ip(ip));
    }
    if bracketed || zoned {
        // Brackets and zone ids only decorate an IPv6 literal.
        return None;
    }
    parse_inet_aton(address).map(normalize_ip)
}

/// `inet_aton`'s numeric forms: one to four dot-separated parts, each decimal, octal (a leading 0)
/// or hexadecimal (`0x`), the last part filling the rest of the 32 bits.
fn parse_inet_aton(host: &str) -> Option<IpAddr> {
    if host.is_empty() {
        return None;
    }
    let parts: Vec<&str> = host.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let values: Vec<u64> = parts.iter().map(|part| aton_part(part)).collect::<Option<_>>()?;
    let count = values.len();
    let mut value: u64 = 0;
    for (index, part) in values.iter().enumerate() {
        let bits = if index + 1 == count { 8 * (5 - count) } else { 8 };
        if *part >= (1_u64 << bits) {
            return None;
        }
        value = (value << bits) | *part;
    }
    Some(IpAddr::V4(std::net::Ipv4Addr::from(value as u32)))
}

fn aton_part(part: &str) -> Option<u64> {
    if part.is_empty() {
        return None;
    }
    if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
        if hex.is_empty() || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        return u64::from_str_radix(hex, 16).ok();
    }
    if part.len() > 1 && part.starts_with('0') {
        if !part.chars().all(|c| ('0'..='7').contains(&c)) {
            return None;
        }
        return u64::from_str_radix(&part[1..], 8).ok();
    }
    if !part.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    part.parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(lines: &[&str], action: ProxyRuleAction) -> ProxyRule {
        ProxyRule { enabled: true, name: None, entries: lines.iter().map(|line| (*line).to_string()).collect(), action }
    }

    fn decide(rules: &ProxyRules, destination: &str) -> (Option<usize>, ProxyRuleAction) {
        let (target, port) = parse_destination_and_port(destination).unwrap();
        let context = RuleContext { port: Some(port.unwrap_or(443)), ..RuleContext::default() };
        let decision = compile(rules).unwrap().decide(&target, &context);
        (decision.rule_index, decision.action)
    }

    fn decide_in(rules: &ProxyRules, destination: &str, port: u16, network: ProxyNetwork, process: Option<&str>) -> (Option<usize>, ProxyRuleAction) {
        let target = parse_destination(destination).unwrap();
        let decision = compile(rules).unwrap().decide(&target, &RuleContext::new(port, network, process));
        (decision.rule_index, decision.action)
    }

    /// Lines of one group are alternatives, and every group a rule has must match: `network:udp` +
    /// `port:443` is QUIC only; a program rule with no destination takes all its connections; a rule
    /// with only a destination does not look at the program, port or network.
    #[test]
    fn groups_of_a_rule_all_match_and_lines_of_a_group_are_alternatives() {
        let rules = ProxyRules {
            rules: vec![
                rule(&["network:udp", "port:443"], ProxyRuleAction::Block),
                rule(&["process:Telegram.exe", "process:C:\\Apps\\steam.exe"], ProxyRuleAction::Direct),
                rule(&["keyword:video", "suffix:*.media.example", "port:80", "port:8000-8100"], ProxyRuleAction::ViaFriend),
                rule(&["process:browser", ".work.example"], ProxyRuleAction::Direct),
            ],
            otherwise: ProxyRuleAction::Block,
        };
        let udp = ProxyNetwork::Udp;
        let tcp = ProxyNetwork::Tcp;
        assert_eq!(decide_in(&rules, "site.test", 443, udp, None), (Some(0), ProxyRuleAction::Block), "QUIC");
        assert_eq!(decide_in(&rules, "site.test", 443, tcp, None), (None, ProxyRuleAction::Block), "TCP 443 is not QUIC");
        assert_eq!(decide_in(&rules, "site.test", 53, udp, None).0, None, "UDP to 53 is not QUIC");
        assert_eq!(decide_in(&rules, "site.test", 443, tcp, Some("telegram.EXE")).0, Some(1), "the file name, any case");
        assert_eq!(decide_in(&rules, "203.0.113.7", 5000, udp, Some("D:\\Games\\Steam.exe")).0, Some(1), "folders do not count");
        assert_eq!(decide_in(&rules, "a.myvideo.test", 8050, tcp, None).0, Some(2), "a keyword is a part of the name");
        assert_eq!(decide_in(&rules, "x.media.example", 80, tcp, None).0, Some(2));
        assert_eq!(decide_in(&rules, "x.media.example", 443, tcp, None).0, None, "the port group must match too");
        assert_eq!(decide_in(&rules, "git.work.example", 22, tcp, Some("browser")).0, Some(3));
        assert_eq!(decide_in(&rules, "git.work.example", 22, tcp, Some("other")).0, None, "the program group must match too");
        assert_eq!(decide_in(&rules, "git.work.example", 22, tcp, None).0, None, "an unknown program matches no program line");
        assert!(compile(&rules).unwrap().needs_process());
    }

    /// Bad kind lines are refused with their place; a known kind is read without regard to case, and
    /// an IPv6 network is not taken for a kind.
    #[test]
    fn kind_lines_are_checked() {
        let rules = ProxyRules {
            rules: vec![rule(
                &["port:0", "port:9-8", "network:sctp", "keyword:two words", "process:a|b", "ip:example", "PORT:443", "fe80::/10", "Network:UDP"],
                ProxyRuleAction::Block,
            )],
            otherwise: ProxyRuleAction::Direct,
        };
        let errors: Vec<_> = validate_proxy_rules(&rules).into_iter().map(|error| (error.line_index, error.message)).collect();
        assert_eq!(
            errors,
            vec![
                (Some(0), "not a valid port".to_string()),
                (Some(1), "not a valid port".to_string()),
                (Some(2), "not tcp or udp".to_string()),
                (Some(3), "not a valid keyword".to_string()),
                (Some(4), "not a valid program".to_string()),
                (Some(5), "not a valid network".to_string()),
            ]
        );
    }

    /// geoip matches addresses by the list's ranges (merged, binary search), geosite names exactly or
    /// under a `+.` entry; a list not at hand makes its line match nothing (not everything).
    #[test]
    fn geo_lines_match_by_their_lists_and_a_missing_list_matches_nothing() {
        let rules = ProxyRules {
            rules: vec![
                rule(&["geosite:ads"], ProxyRuleAction::Block),
                rule(&["geoip:zz", "network:udp"], ProxyRuleAction::Direct),
                rule(&["geoip:missing"], ProxyRuleAction::Direct),
            ],
            otherwise: ProxyRuleAction::ViaFriend,
        };
        let mut lists = GeoLists::default();
        lists.site.insert("ads".into(), Arc::new(parse_geosite_list("tracker.example\n+.ads.example\n# a comment\nnot a name!\n")));
        lists.ip.insert(
            "zz".into(),
            Arc::new(parse_geoip_list("203.0.113.0/25\n203.0.113.128/25\n198.51.100.7\n2001:db8::/32\njunk\n")),
        );
        let compiled = compile_with(&rules, &lists).unwrap();
        let udp = RuleContext::new(443, ProxyNetwork::Udp, None);
        let decide = |destination: &str| compiled.decide(&parse_destination(destination).unwrap(), &udp).rule_index;
        assert_eq!(decide("tracker.example"), Some(0));
        assert_eq!(decide("x.tracker.example"), None, "a bare entry is exact");
        assert_eq!(decide("ads.example"), Some(0));
        assert_eq!(decide("a.b.ads.example"), Some(0));
        assert_eq!(decide("203.0.113.200"), Some(1), "the two halves are one range");
        assert_eq!(decide("198.51.100.7"), Some(1));
        assert_eq!(decide("198.51.100.8"), None);
        assert_eq!(decide("[2001:db8::5]:443"), Some(1));
        assert_eq!(decide("[::ffff:203.0.113.1]:443"), Some(1), "an embedded IPv4 is that IPv4");
        assert_eq!(compiled.decide(&parse_destination("203.0.113.1").unwrap(), &RuleContext::new(443, ProxyNetwork::Tcp, None)).rule_index, None);
        assert_eq!(
            geo_lists_named(&rules).into_iter().collect::<Vec<_>>(),
            vec![(GeoKind::Ip, "missing".into()), (GeoKind::Ip, "zz".into()), (GeoKind::Site, "ads".into())]
        );
        let bad = ProxyRules { rules: vec![rule(&["geoip:", "geosite:a b", "geoip:../x"], ProxyRuleAction::Block)], otherwise: ProxyRuleAction::Direct };
        assert_eq!(validate_proxy_rules(&bad).len(), 3);
    }

    /// An empty rule (no lines) matches nothing; a rule without a destination is not consulted for
    /// blocks of resolved addresses; a block's other groups must match the connection.
    #[test]
    fn a_block_of_resolved_addresses_respects_its_other_groups() {
        let rules = ProxyRules {
            rules: vec![
                rule(&[], ProxyRuleAction::Block),
                rule(&["10.0.0.0/8", "network:udp"], ProxyRuleAction::Block),
                rule(&[".corp.example"], ProxyRuleAction::Direct),
            ],
            otherwise: ProxyRuleAction::ViaFriend,
        };
        assert_eq!(decide(&rules, "other.example").0, None, "the empty rule matches nothing");
        let compiled = compile(&rules).unwrap();
        let ip = "10.1.1.1".parse().unwrap();
        assert!(!compiled.blocks_resolved(Some(2), ip, &RuleContext::new(443, ProxyNetwork::Tcp, None)));
        assert!(compiled.blocks_resolved(Some(2), ip, &RuleContext::new(443, ProxyNetwork::Udp, None)));
    }

    /// The first enabled rule that matches decides; a disabled one is skipped; nothing matching goes
    /// to «Всё остальное».
    #[test]
    fn the_first_enabled_matching_rule_decides() {
        let mut rules = ProxyRules {
            rules: vec![
                rule(&["files.example"], ProxyRuleAction::Direct),
                rule(&[".example"], ProxyRuleAction::ViaFriend),
                rule(&["files.example"], ProxyRuleAction::Block),
            ],
            otherwise: ProxyRuleAction::Block,
        };
        assert_eq!(decide(&rules, "files.example"), (Some(0), ProxyRuleAction::Direct));
        assert_eq!(decide(&rules, "a.files.example:443"), (Some(1), ProxyRuleAction::ViaFriend));
        assert_eq!(decide(&rules, "other.test"), (None, ProxyRuleAction::Block));
        rules.rules[0].enabled = false;
        assert_eq!(decide(&rules, "files.example"), (Some(1), ProxyRuleAction::ViaFriend), "the disabled rule is skipped");
    }

    /// A name is matched by names and suffixes only, an address by addresses and CIDR only; an address
    /// written as a name is an address. A suffix matches on a label boundary.
    #[test]
    fn names_match_names_and_addresses_match_addresses() {
        let rules = ProxyRules {
            rules: vec![
                rule(&["203.0.113.0/24", "2001:db8::/32"], ProxyRuleAction::Block),
                rule(&["*.example"], ProxyRuleAction::Direct),
            ],
            otherwise: ProxyRuleAction::ViaFriend,
        };
        assert_eq!(decide(&rules, "203.0.113.7").1, ProxyRuleAction::Block);
        assert_eq!(decide(&rules, "3405803783").1, ProxyRuleAction::Block, "decimal 203.0.113.7");
        assert_eq!(decide(&rules, "[::ffff:203.0.113.7]:443").1, ProxyRuleAction::Block, "mapped");
        assert_eq!(decide(&rules, "[2001:db8::1]:80").1, ProxyRuleAction::Block);
        assert_eq!(decide(&rules, "example").1, ProxyRuleAction::Direct, "the suffix covers the name itself");
        assert_eq!(decide(&rules, "www.example").1, ProxyRuleAction::Direct);
        assert_eq!(decide(&rules, "badexample").1, ProxyRuleAction::ViaFriend, "not on a label boundary");
        assert_eq!(decide(&rules, "WWW.Example.").1, ProxyRuleAction::Direct, "case and the trailing dot");
    }

    /// Lines are normalised as names are: IDNA, case, a trailing dot; a mapped IPv6 network is its IPv4.
    #[test]
    fn rule_lines_are_normalised() {
        let rules = ProxyRules {
            rules: vec![rule(&["Bücher.Example.", "::ffff:192.0.2.0/120"], ProxyRuleAction::Block)],
            otherwise: ProxyRuleAction::ViaFriend,
        };
        assert_eq!(decide(&rules, "xn--bcher-kva.example").1, ProxyRuleAction::Block);
        assert_eq!(decide(&rules, "192.0.2.9").1, ProxyRuleAction::Block);
    }

    /// A network written in an IPv6 form that embeds IPv4 (NAT64, 6to4) is its IPv4 network, as the
    /// addresses it is compared with are; one that cuts into the embedded IPv4 is refused.
    #[test]
    fn embedded_ipv4_networks_are_their_ipv4() {
        let rules = ProxyRules {
            rules: vec![rule(&["2002:c000:0200::/40"], ProxyRuleAction::Block), rule(&["64:ff9b::/96"], ProxyRuleAction::Direct)],
            otherwise: ProxyRuleAction::ViaFriend,
        };
        assert_eq!(decide(&rules, "192.0.2.9"), (Some(0), ProxyRuleAction::Block), "6to4 /40 is 192.0.2.0/24");
        assert_eq!(decide(&rules, "8.8.8.8"), (Some(1), ProxyRuleAction::Direct), "NAT64 /96 is every IPv4 address");
        assert_eq!(decide(&rules, "64:ff9b::8.8.8.8"), (Some(1), ProxyRuleAction::Direct));
        assert_eq!(decide(&rules, "2001:db8::1"), (None, ProxyRuleAction::ViaFriend));
        let cut = ProxyRules { rules: vec![rule(&["2002:c000:0201:1::/64"], ProxyRuleAction::Block)], otherwise: ProxyRuleAction::ViaFriend };
        assert!(!validate_proxy_rules(&cut).is_empty(), "a /64 inside 6to4 cuts below the IPv4 address");
        let local = ProxyRules { rules: vec![rule(&["::1/128", "::/128"], ProxyRuleAction::Block)], otherwise: ProxyRuleAction::ViaFriend };
        assert_eq!(decide(&local, "::1").1, ProxyRuleAction::Block, "`::1` stays itself");
    }

    /// The default list sends the local network directly and everything else through the friend.
    #[test]
    fn the_default_list_keeps_the_local_network_direct() {
        let rules = default_proxy_rules();
        for local in ["192.168.1.5", "10.1.2.3", "localhost", "printer.local", "[fe80::1]:80", "127.0.0.1"] {
            assert_eq!(decide(&rules, local), (Some(0), ProxyRuleAction::Direct), "{local}");
        }
        assert_eq!(decide(&rules, "example.org"), (None, ProxyRuleAction::ViaFriend));
        assert_eq!(decide(&rules, "8.8.8.8"), (None, ProxyRuleAction::ViaFriend));
    }

    /// A refused list names each bad line and rule; the limits are checked; empty lines are skipped.
    #[test]
    fn a_bad_list_is_refused_with_every_place() {
        let rules = ProxyRules {
            rules: vec![
                rule(&["good.example", "", "not a host", "10.0.0.0/33"], ProxyRuleAction::Block),
                ProxyRule { name: Some("x".repeat(MAX_NAME_CHARS + 1)), ..rule(&[], ProxyRuleAction::Direct) },
                rule(&[&"a".repeat(MAX_LINE_CHARS + 1)], ProxyRuleAction::Direct),
            ],
            otherwise: ProxyRuleAction::ViaFriend,
        };
        let errors = validate_proxy_rules(&rules);
        let places: Vec<(Option<usize>, Option<usize>)> = errors.iter().map(|error| (error.rule_index, error.line_index)).collect();
        assert_eq!(places, vec![(Some(0), Some(2)), (Some(0), Some(3)), (Some(1), None), (Some(2), Some(0))], "{errors:?}");

        let too_many = ProxyRules { rules: vec![rule(&[], ProxyRuleAction::Direct); MAX_RULES + 1], otherwise: ProxyRuleAction::ViaFriend };
        assert_eq!(validate_proxy_rules(&too_many)[0].rule_index, None);
        assert!(validate_proxy_rules(&default_proxy_rules()).is_empty());
    }

    /// An address a «Напрямую» name resolved to is checked against the «Блокировать» address lines
    /// before the rule that chose «Напрямую» — not against the ones after it.
    #[test]
    fn a_resolved_address_meets_the_blocks_before_the_direct_rule() {
        let rules = ProxyRules {
            rules: vec![
                rule(&["10.0.0.0/8"], ProxyRuleAction::Block),
                rule(&[".corp.example"], ProxyRuleAction::Direct),
                rule(&["192.168.0.0/16"], ProxyRuleAction::Block),
            ],
            otherwise: ProxyRuleAction::Direct,
        };
        let compiled = compile(&rules).unwrap();
        let tcp = RuleContext::new(443, ProxyNetwork::Tcp, None);
        assert!(compiled.blocks_resolved(Some(1), "10.1.1.1".parse().unwrap(), &tcp));
        assert!(!compiled.blocks_resolved(Some(1), "192.168.1.1".parse().unwrap(), &tcp), "after the deciding rule");
        assert!(compiled.blocks_resolved(None, "192.168.1.1".parse().unwrap(), &tcp), "«Всё остальное» meets every block");
    }

    /// «Проверить назначение» names the rule and its action.
    #[test]
    fn a_destination_check_names_the_rule() {
        let rules = ProxyRules {
            rules: vec![ProxyRule { name: Some("Работа".into()), ..rule(&[".work.example"], ProxyRuleAction::ViaFriend) }],
            otherwise: ProxyRuleAction::Direct,
        };
        let check = check_proxy_destination(&rules, "git.work.example:22", ProxyNetwork::Tcp, None).unwrap();
        assert_eq!(check, ProxyDestinationCheck { rule_index: Some(0), rule_name: Some("Работа".into()), action: ProxyRuleAction::ViaFriend });
        assert_eq!(check_proxy_destination(&rules, "other.example", ProxyNetwork::Tcp, None).unwrap().rule_index, None);
        assert!(check_proxy_destination(&rules, "", ProxyNetwork::Tcp, None).is_err());
    }

    /// Every numeric form a resolver accepts for an address is that address here, so none reaches a
    /// check as a name: dotted, shortened, decimal, octal, hexadecimal, IPv4-mapped, bracketed IPv6
    /// and a zone id.
    #[test]
    fn every_numeric_host_form_is_the_address_a_resolver_reads() {
        for (text, expected) in [
            ("203.0.113.7", "203.0.113.7"),
            ("3405803783", "203.0.113.7"),
            ("0xcb.0x0.0x71.0x7", "203.0.113.7"),
            ("0x7f.1", "127.0.0.1"),
            ("0313.0.0161.07", "203.0.113.7"),
            ("203.7", "203.0.0.7"),
        ] {
            assert_eq!(numeric_host(text), Some(expected.parse().unwrap()), "{text}");
        }
        assert_eq!(numeric_host("[::ffff:203.0.113.7]"), Some("203.0.113.7".parse().unwrap()));
        assert_eq!(numeric_host("::ffff:203.0.113.7"), Some("203.0.113.7".parse().unwrap()));
        assert_eq!(numeric_host("[::1]"), Some("::1".parse().unwrap()));
        assert_eq!(numeric_host("fe80::1%eth0"), Some("fe80::1".parse().unwrap()));
        // Names are not addresses.
        for name in ["files.example", "localhost", "intranet", "360.cn", "1.2.3.4.5"] {
            assert_eq!(numeric_host(name), None, "{name}");
        }
    }

    /// NAT64, 6to4, IPv4-mapped and IPv4-compatible addresses are the IPv4 they carry; `::` and `::1`
    /// stay IPv6.
    #[test]
    fn embedded_ipv4_forms_are_their_ipv4() {
        for text in ["::ffff:203.0.113.7", "64:ff9b::203.0.113.7", "2002:cb00:7107::", "::203.0.113.7"] {
            assert_eq!(normalize_ip(text.parse().unwrap()), "203.0.113.7".parse::<IpAddr>().unwrap(), "{text}");
        }
        for text in ["::", "::1", "2001:db8::1"] {
            assert_eq!(normalize_ip(text.parse().unwrap()), text.parse::<IpAddr>().unwrap(), "{text}");
        }
    }
}
