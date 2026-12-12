//! Host networking for container instances: the shared `ferro0` bridge, IPv4 forwarding,
//! NAT and firewall rules, a DHCP/DNS server on the bridge and one veth pair per instance.
//!
//! # Ownership and cleanup
//!
//! The daemon records which resources this process created itself:
//!
//! - the bridge and each host veth, by name and interface index, so a link that was replaced
//!   under the same name is never deleted;
//! - a forwarding value it changed;
//! - firewall rules tagged with a comment unique to this process, so rules from earlier
//!   daemons or the administrator are never adopted or removed, even with a similar tag;
//! - the dnsmasq process it started, confirmed by its command line.
//!
//! Once the last instance network is released and no interface is still attached to the
//! bridge, only those resources are removed again. Anything existing before is never touched.
//! When ownership or use cannot be confirmed, the resource is kept and the next release tries
//! again.

mod host;

#[cfg(test)]
mod fake;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result};
use host::{CmdOutput, NetHost, SystemHost};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{LazyLock, Mutex, MutexGuard};
use tracing::{debug, info, warn};

const BRIDGE_NAME: &str = "ferro0";
const BRIDGE_CIDR: &str = "10.177.0.1/24";
const BRIDGE_SUBNET: &str = "10.177.0.0/24";
const BRIDGE_GATEWAY: &str = "10.177.0.1";
const IP_FORWARD_PATH: &str = "/proc/sys/net/ipv4/ip_forward";
const DNSMASQ_PID_FILE: &str = "/run/ferrodroid/dnsmasq.pid";
const DNSMASQ_PID_FILE_ARG: &str = "--pid-file=/run/ferrodroid/dnsmasq.pid";
const DNSMASQ_INTERFACE_ARG: &str = "--interface=ferro0";
const DNSMASQ_ARGS: &[&str] = &[
    "--conf-file=/dev/null",
    "--no-hosts",
    "--bind-interfaces",
    "--except-interface=lo",
    DNSMASQ_INTERFACE_ARG,
    "--listen-address=10.177.0.1",
    "--dhcp-range=10.177.0.10,10.177.0.240,255.255.255.0,12h",
    "--dhcp-option=3,10.177.0.1",
    "--dhcp-option=6,1.1.1.1,8.8.8.8",
    "--dhcp-leasefile=/run/ferrodroid/dnsmasq.leases",
    DNSMASQ_PID_FILE_ARG,
];

/// Prefix of the firewall rule comment. The full tag adds the daemon PID and start time.
const RULE_TAG_PREFIX: &str = "ferrodroid";

/// Upper bound for deleting repeated copies of one rule, so a misbehaving `iptables` can never
/// keep the loop running.
const MAX_RULE_COPIES: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Placement {
    Append,
    /// Index 1 of the chain, above host firewalls such as `ufw` that would drop DHCP, DNS and
    /// forwarded traffic.
    Top,
}

#[derive(Clone, Copy, Debug)]
struct FirewallRule {
    table: &'static str,
    chain: &'static str,
    matches: &'static [&'static str],
    target: &'static str,
    placement: Placement,
}

/// NAT for the guest subnet plus DHCP, DNS and forwarding on the bridge.
const FIREWALL_RULES: &[FirewallRule] = &[
    FirewallRule {
        table: "nat",
        chain: "POSTROUTING",
        matches: &["-s", BRIDGE_SUBNET, "!", "-o", BRIDGE_NAME],
        target: "MASQUERADE",
        placement: Placement::Append,
    },
    FirewallRule {
        table: "filter",
        chain: "INPUT",
        matches: &["-i", BRIDGE_NAME, "-p", "udp", "--dport", "67"],
        target: "ACCEPT",
        placement: Placement::Top,
    },
    FirewallRule {
        table: "filter",
        chain: "INPUT",
        matches: &["-i", BRIDGE_NAME, "-p", "udp", "--dport", "53"],
        target: "ACCEPT",
        placement: Placement::Top,
    },
    FirewallRule {
        table: "filter",
        chain: "INPUT",
        matches: &["-i", BRIDGE_NAME, "-p", "tcp", "--dport", "53"],
        target: "ACCEPT",
        placement: Placement::Top,
    },
    FirewallRule {
        table: "filter",
        chain: "FORWARD",
        matches: &["-i", BRIDGE_NAME],
        target: "ACCEPT",
        placement: Placement::Top,
    },
    FirewallRule {
        table: "filter",
        chain: "FORWARD",
        matches: &["-o", BRIDGE_NAME],
        target: "ACCEPT",
        placement: Placement::Top,
    },
];

impl FirewallRule {
    /// Arguments for `iptables` with operation `op` (`-C`, `-A`, `-I` or `-D`) and comment `tag`.
    fn args<'a>(&self, op: &'static str, tag: &'a str) -> Vec<&'a str> {
        let mut args = vec!["-t", self.table, op, self.chain];
        if op == "-I" {
            args.push("1");
        }
        args.extend_from_slice(self.matches);
        args.extend_from_slice(&["-m", "comment", "--comment", tag]);
        args.extend_from_slice(&["-j", self.target]);
        args
    }

    fn add_op(&self) -> &'static str {
        match self.placement {
            Placement::Append => "-A",
            Placement::Top => "-I",
        }
    }
}

/// A rule comment no other daemon process uses: a later daemon with the same PID still has a
/// different start time.
fn process_rule_tag() -> String {
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    format!("{RULE_TAG_PREFIX}-{}-{started:x}", std::process::id())
}

/// Host side of the veth pair for a network slot (at most 11 bytes, below IFNAMSIZ).
pub fn host_veth_name(instance_slot: u16) -> String {
    format!("vethfd{instance_slot}")
}

fn peer_veth_name(instance_slot: u16) -> String {
    format!("eth0fd{instance_slot}")
}

/// A link this process created, identified by name and interface index.
#[derive(Clone, Debug, PartialEq, Eq)]
struct OwnedLink {
    name: String,
    index: u32,
}

/// Host network state that this daemon process created and must release again.
#[derive(Debug)]
struct NetState {
    /// Comment marking firewall rules installed by this process.
    rule_tag: String,
    /// Slots whose veth is being configured or is attached.
    active_slots: BTreeSet<u16>,
    /// Host veths this process created, by slot.
    owned_veths: BTreeMap<u16, OwnedLink>,
    /// `ferro0`, if this process created it.
    bridge: Option<OwnedLink>,
    /// IPv4 forwarding value found before this process enabled forwarding.
    forward_before: Option<String>,
    /// Indexes into [`FIREWALL_RULES`] that this process installed with `rule_tag`.
    owned_rules: BTreeSet<usize>,
    /// The dnsmasq process this process started, confirmed by its command line.
    dnsmasq_pid: Option<u32>,
}

impl NetState {
    fn new(rule_tag: String) -> Self {
        Self {
            rule_tag,
            active_slots: BTreeSet::new(),
            owned_veths: BTreeMap::new(),
            bridge: None,
            forward_before: None,
            owned_rules: BTreeSet::new(),
            dnsmasq_pid: None,
        }
    }

    fn owns_shared_state(&self) -> bool {
        self.bridge.is_some()
            || self.forward_before.is_some()
            || !self.owned_rules.is_empty()
            || self.dnsmasq_pid.is_some()
    }
}

/// Serializes all network setup and release, so a release can never remove state that a
/// concurrent start is about to use.
struct HostNetwork {
    state: Mutex<NetState>,
}

static HOST_NETWORK: LazyLock<HostNetwork> = LazyLock::new(|| HostNetwork::new(process_rule_tag()));

impl HostNetwork {
    fn new(rule_tag: String) -> Self {
        Self {
            state: Mutex::new(NetState::new(rule_tag)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, NetState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn attach(
        &self,
        host: &mut dyn NetHost,
        instance_slot: u16,
        container_pid: u32,
        ip_address: &str,
        mac_address: &str,
    ) -> Result<()> {
        let mut state = self.lock();
        state.active_slots.insert(instance_slot);
        let result = ensure_shared(&mut state, host).and_then(|()| {
            setup_veth(
                &mut state,
                host,
                instance_slot,
                container_pid,
                ip_address,
                mac_address,
            )
        });
        if let Err(err) = result {
            if let Err(cleanup_err) = release_owned_veth(&mut state, host, instance_slot) {
                warn!(
                    cleanup_err = %format!("{cleanup_err:#}"),
                    slot = instance_slot,
                    "could not remove partially configured veth; a later stop retries"
                );
            }
            state.active_slots.remove(&instance_slot);
            release_if_unused(&mut state, host);
            return Err(err);
        }

        info!(
            pid = container_pid,
            ip = ip_address,
            mac = mac_address,
            "configured isolated container network"
        );
        Ok(())
    }

    fn detach(&self, host: &mut dyn NetHost, instance_slot: u16) -> Result<()> {
        let mut state = self.lock();
        release_owned_veth(&mut state, host, instance_slot)?;
        state.active_slots.remove(&instance_slot);
        release_if_unused(&mut state, host);
        Ok(())
    }
}

/// Attaches a container process's network namespace to `ferro0` via a veth pair,
/// assigns its deterministic IP (`10.177.0.<slot+2>/24`), MAC, and default gateway.
///
/// The caller owns the slot exclusively. An existing interface with the slot's veth names is
/// never replaced: the attach fails instead. If a later step fails, the veth pair created here
/// is deleted again, and shared state created for this attempt is rolled back when no other
/// instance uses it.
pub fn attach_instance_network(
    instance_slot: u16,
    container_pid: u32,
    ip_address: &str,
    mac_address: &str,
) -> Result<()> {
    HOST_NETWORK.attach(
        &mut SystemHost,
        instance_slot,
        container_pid,
        ip_address,
        mac_address,
    )
}

/// Deletes the host veth this daemon created for a slot (which also removes its peer). A slot
/// without such a veth, for example after a failed attach, is a no-op that never touches an
/// interface of the same name. A veth that is already gone counts as success.
///
/// When this was the last instance network, the shared state this daemon created is released
/// as well. Failing to release shared state is logged and retried on the next release; it never
/// fails the call, because the slot itself is clean.
pub fn cleanup_instance_network(instance_slot: u16) -> Result<()> {
    HOST_NETWORK.detach(&mut SystemHost, instance_slot)
}

/// Recognizes iproute2's messages for a link that does not exist.
pub fn is_missing_link_error(stderr: &str) -> bool {
    stderr.contains("Cannot find device") || stderr.contains("does not exist")
}

// ---------------------------------------------------------------------------------------------
// Link identity
// ---------------------------------------------------------------------------------------------

/// The interface index of `name`, or `None` if no such link exists. Output that cannot be
/// parsed is an error, never absence.
fn link_index(host: &mut dyn NetHost, name: &str) -> Result<Option<u32>> {
    let args = ["-o", "link", "show", "dev", name];
    let out = host
        .run("ip", &args)
        .with_context(|| format!("failed to run `ip {}`", args.join(" ")))?;
    if !out.success {
        if is_missing_link_error(&out.stderr) {
            return Ok(None);
        }
        anyhow::bail!("`ip {}` failed: {}", args.join(" "), out.stderr.trim());
    }
    let mut lines = out.stdout.lines().filter(|line| !line.trim().is_empty());
    match (lines.next().and_then(parse_link_line), lines.next()) {
        (Some((index, found)), None) if found == name => Ok(Some(index)),
        _ => anyhow::bail!(
            "unexpected `ip {}` output: {:?}",
            args.join(" "),
            out.stdout
        ),
    }
}

/// Splits a line like `7: vethfd3@if6: <BROADCAST,...> mtu 1500 ...` into index and name.
fn parse_link_line(line: &str) -> Option<(u32, String)> {
    let mut fields = line.splitn(3, ": ");
    let index = fields.next()?.trim().parse().ok()?;
    let name = fields.next()?.split('@').next()?.trim();
    fields.next()?;
    (!name.is_empty()).then(|| (index, name.to_string()))
}

#[derive(Debug, PartialEq, Eq)]
enum LinkRelease {
    Deleted,
    Gone,
    /// Another link now uses the name; it was left alone.
    Replaced,
}

/// Deletes an owned link after confirming that the name still refers to it.
fn delete_owned_link(host: &mut dyn NetHost, link: &OwnedLink) -> Result<LinkRelease> {
    match link_index(host, &link.name)? {
        None => Ok(LinkRelease::Gone),
        Some(index) if index != link.index => {
            warn!(
                link = %link.name,
                owned_index = link.index,
                current_index = index,
                "link was replaced by another interface with the same name; leaving it"
            );
            Ok(LinkRelease::Replaced)
        }
        Some(_) => {
            let out = host
                .run("ip", &["link", "del", &link.name])
                .with_context(|| format!("failed to run `ip link del {}`", link.name))?;
            if out.success || is_missing_link_error(&out.stderr) {
                debug!(link = %link.name, index = link.index, "deleted owned link");
                return Ok(LinkRelease::Deleted);
            }
            anyhow::bail!("`ip link del {}` failed: {}", link.name, out.stderr.trim())
        }
    }
}

/// Records a link created a moment ago. If its index cannot be read, the link is left in place
/// unowned, because its identity cannot be confirmed for a later deletion.
fn confirm_created_link(host: &mut dyn NetHost, name: &str) -> Result<OwnedLink> {
    match link_index(host, name) {
        Ok(Some(index)) => Ok(OwnedLink {
            name: name.to_string(),
            index,
        }),
        Ok(None) => anyhow::bail!("created {name} but it disappeared right away"),
        Err(err) => Err(err.context(format!(
            "created {name} but could not confirm its identity; it is left in place"
        ))),
    }
}

// ---------------------------------------------------------------------------------------------
// Shared setup
// ---------------------------------------------------------------------------------------------

/// Ensures the bridge, forwarding, firewall rules and dnsmasq. Only a bridge failure is fatal;
/// the other parts are best effort, as before.
fn ensure_shared(state: &mut NetState, host: &mut dyn NetHost) -> Result<()> {
    ensure_bridge(state, host)?;
    ensure_forwarding(state, host);
    for index in 0..FIREWALL_RULES.len() {
        ensure_rule(state, host, index);
    }
    ensure_dnsmasq(state, host);
    Ok(())
}

/// Ensures `ferro0` exists with `10.177.0.1/24`. A bridge created here and left half
/// configured is deleted again. A bridge that existed before, or replaced ours under the same
/// name, is used as is and never owned.
fn ensure_bridge(state: &mut NetState, host: &mut dyn NetHost) -> Result<()> {
    let current = link_index(host, BRIDGE_NAME)?;
    if let Some(owned) = &state.bridge
        && current != Some(owned.index)
    {
        warn!(
            bridge = BRIDGE_NAME,
            "the bridge this daemon created is gone or was replaced; it is no longer owned"
        );
        state.bridge = None;
    }
    if current.is_some() {
        return Ok(());
    }

    run_checked(
        host,
        "ip",
        &["link", "add", "name", BRIDGE_NAME, "type", "bridge"],
    )?;
    let owned = confirm_created_link(host, BRIDGE_NAME)?;
    state.bridge = Some(owned.clone());

    let configured = run_checked(
        host,
        "ip",
        &["addr", "add", BRIDGE_CIDR, "dev", BRIDGE_NAME],
    )
    .and_then(|_| run_checked(host, "ip", &["link", "set", BRIDGE_NAME, "up"]));
    if let Err(err) = configured {
        match delete_owned_link(host, &owned) {
            Ok(_) => state.bridge = None,
            Err(cleanup_err) => warn!(
                cleanup_err = %format!("{cleanup_err:#}"),
                bridge = BRIDGE_NAME,
                "could not remove partially configured bridge"
            ),
        }
        return Err(err.context(format!("failed to configure bridge {BRIDGE_NAME}")));
    }

    info!(
        bridge = BRIDGE_NAME,
        cidr = BRIDGE_CIDR,
        index = owned.index,
        "created host bridge"
    );
    Ok(())
}

/// Enables IPv4 forwarding and remembers the previous value if this process changed it.
fn ensure_forwarding(state: &mut NetState, host: &mut dyn NetHost) {
    let before = host
        .read_file(IP_FORWARD_PATH)
        .map(|value| value.trim().to_string());
    if matches!(&before, Ok(value) if value == "1") {
        return;
    }
    match host.write_file(IP_FORWARD_PATH, "1") {
        Ok(()) => match before {
            Ok(previous) => {
                if state.forward_before.is_none() {
                    info!(previous = %previous, "enabled net.ipv4.ip_forward");
                    state.forward_before = Some(previous);
                }
            }
            Err(err) => warn!(
                %err,
                "enabled net.ipv4.ip_forward without knowing its previous value; it will not be restored"
            ),
        },
        Err(err) => warn!(%err, "failed to enable net.ipv4.ip_forward"),
    }
}

/// Outcome of an `iptables` check or delete.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RuleProbe {
    /// The command succeeded: the rule exists (`-C`) or one copy was deleted (`-D`).
    Matched,
    /// iptables confirmed that no such rule exists.
    Absent,
    /// iptables could not run or failed for another reason, such as a held xtables lock.
    Unknown,
}

/// Recognizes the iptables message for a rule that does not exist (legacy and nft).
fn is_missing_rule_error(stderr: &str) -> bool {
    stderr.contains("does a matching rule exist")
}

fn iptables(host: &mut dyn NetHost, args: &[&str]) -> RuleProbe {
    match host.run("iptables", args) {
        Ok(out) if out.success => RuleProbe::Matched,
        Ok(out) if is_missing_rule_error(&out.stderr) => RuleProbe::Absent,
        Ok(out) => {
            debug!(stderr = %out.stderr.trim(), args = ?args, "iptables failed");
            RuleProbe::Unknown
        }
        Err(err) => {
            warn!(%err, "failed to run iptables");
            RuleProbe::Unknown
        }
    }
}

/// Deletes every copy of a rule carrying this process's tag. Fails if iptables cannot confirm
/// that none is left.
fn delete_own_copies(host: &mut dyn NetHost, rule: &FirewallRule, tag: &str) -> Result<()> {
    let delete = rule.args("-D", tag);
    for _ in 0..MAX_RULE_COPIES {
        match iptables(host, &delete) {
            RuleProbe::Matched => {}
            RuleProbe::Absent => return Ok(()),
            RuleProbe::Unknown => {
                anyhow::bail!("could not delete {} rule {tag}", rule.chain)
            }
        }
    }
    anyhow::bail!(
        "{} rule {tag} still present after {MAX_RULE_COPIES} deletions",
        rule.chain
    )
}

/// Installs one copy of a rule with this process's tag and records it as owned. Rules with
/// any other comment, including tags of earlier FerroDroid daemons, are never touched. If the
/// tagged rule cannot be installed, nothing is installed in its place.
fn ensure_rule(state: &mut NetState, host: &mut dyn NetHost, index: usize) {
    let rule = &FIREWALL_RULES[index];
    let tag = state.rule_tag.clone();
    match rule.placement {
        Placement::Append => match iptables(host, &rule.args("-C", &tag)) {
            RuleProbe::Matched => {
                state.owned_rules.insert(index);
                return;
            }
            RuleProbe::Absent => {}
            RuleProbe::Unknown => {
                warn!(
                    chain = rule.chain,
                    "cannot check firewall rule; not adding it to avoid a duplicate"
                );
                return;
            }
        },
        Placement::Top => {
            // Move this process's own copy back to the top.
            if let Err(err) = delete_own_copies(host, rule, &tag) {
                warn!(err = %format!("{err:#}"), "cannot move firewall rule to the top");
                return;
            }
            state.owned_rules.remove(&index);
        }
    }

    match iptables(host, &rule.args(rule.add_op(), &tag)) {
        RuleProbe::Matched => {
            state.owned_rules.insert(index);
        }
        _ => warn!(
            chain = rule.chain,
            "could not install tagged firewall rule (is the iptables comment match available?); guest networking may be limited"
        ),
    }
}

/// Starts dnsmasq on the bridge unless a FerroDroid dnsmasq already serves it. Only a process
/// started here and confirmed through its PID file and command line is owned.
fn ensure_dnsmasq(state: &mut NetState, host: &mut dyn NetHost) {
    if let Some(pid) = state.dnsmasq_pid {
        if is_ferrodroid_dnsmasq(host, pid) {
            return;
        }
        debug!(pid, "owned dnsmasq is gone");
        state.dnsmasq_pid = None;
    }
    if let Some(pid) = read_dnsmasq_pid(host)
        && is_ferrodroid_dnsmasq(host, pid)
    {
        debug!(
            pid,
            "dnsmasq from an earlier daemon is still running; leaving it unmanaged"
        );
        return;
    }

    match host.start_daemon("dnsmasq", DNSMASQ_ARGS) {
        Ok(true) => match read_dnsmasq_pid(host).filter(|&pid| is_ferrodroid_dnsmasq(host, pid)) {
            Some(pid) => {
                info!(pid, "started dnsmasq DHCP/DNS server on ferro0");
                state.dnsmasq_pid = Some(pid);
            }
            None => warn!(
                "started dnsmasq but could not confirm its PID; it will not be stopped automatically"
            ),
        },
        Ok(false) => warn!("dnsmasq exited with non-zero status"),
        Err(err) => {
            warn!(%err, "could not start dnsmasq (install dnsmasq for automatic Android DHCP)")
        }
    }
}

fn read_dnsmasq_pid(host: &mut dyn NetHost) -> Option<u32> {
    let pid = host.read_file(DNSMASQ_PID_FILE).ok()?.trim().parse().ok()?;
    (pid > 0).then_some(pid)
}

fn is_ferrodroid_dnsmasq(host: &mut dyn NetHost, pid: u32) -> bool {
    host.read_file(&format!("/proc/{pid}/cmdline"))
        .is_ok_and(|cmdline| is_ferrodroid_dnsmasq_cmdline(&cmdline))
}

/// A FerroDroid dnsmasq runs the `dnsmasq` binary with our PID file and bridge interface.
fn is_ferrodroid_dnsmasq_cmdline(cmdline: &str) -> bool {
    let mut args = cmdline.split('\0').filter(|arg| !arg.is_empty());
    let Some(program) = args.next() else {
        return false;
    };
    if program.rsplit('/').next() != Some("dnsmasq") {
        return false;
    }
    let args: Vec<&str> = args.collect();
    args.contains(&DNSMASQ_PID_FILE_ARG) && args.contains(&DNSMASQ_INTERFACE_ARG)
}

// ---------------------------------------------------------------------------------------------
// Shared release
// ---------------------------------------------------------------------------------------------

/// Releases owned shared state once no slot is active, no owned veth is left and no interface
/// is attached to the bridge. Anything that cannot be released stays recorded and is retried on
/// the next call.
fn release_if_unused(state: &mut NetState, host: &mut dyn NetHost) {
    if !state.active_slots.is_empty() || !state.owned_veths.is_empty() || !state.owns_shared_state()
    {
        return;
    }
    match bridge_ports(host) {
        Ok(ports) if ports.is_empty() => {}
        Ok(ports) => {
            info!(
                ?ports,
                bridge = BRIDGE_NAME,
                "keeping shared network state: interfaces are still attached to the bridge"
            );
            return;
        }
        Err(err) => {
            warn!(
                err = %format!("{err:#}"),
                "keeping shared network state: cannot tell whether the bridge is in use"
            );
            return;
        }
    }

    stop_owned_dnsmasq(state, host);
    remove_owned_rules(state, host);
    if let Some(bridge) = state.bridge.clone() {
        match delete_owned_link(host, &bridge) {
            Ok(outcome) => {
                info!(bridge = BRIDGE_NAME, ?outcome, "released host bridge");
                state.bridge = None;
            }
            Err(err) => warn!(err = %format!("{err:#}"), "could not remove host bridge"),
        }
    }
    restore_forwarding(state, host);
}

/// Names of the interfaces attached to the bridge. A missing bridge has none. Any line that
/// cannot be parsed makes the whole answer an error.
fn bridge_ports(host: &mut dyn NetHost) -> Result<Vec<String>> {
    let args = ["-o", "link", "show", "master", BRIDGE_NAME];
    let out = host
        .run("ip", &args)
        .with_context(|| format!("failed to run `ip {}`", args.join(" ")))?;
    if !out.success {
        if is_missing_link_error(&out.stderr) {
            return Ok(Vec::new());
        }
        anyhow::bail!("`ip {}` failed: {}", args.join(" "), out.stderr.trim());
    }
    out.stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            parse_link_line(line)
                .map(|(_, name)| name)
                .with_context(|| format!("unexpected bridge port line {line:?}"))
        })
        .collect()
}

fn stop_owned_dnsmasq(state: &mut NetState, host: &mut dyn NetHost) {
    let Some(pid) = state.dnsmasq_pid else {
        return;
    };
    match host.terminate_verified(pid, &is_ferrodroid_dnsmasq_cmdline) {
        Ok(true) => {
            info!(pid, "stopped dnsmasq on ferro0");
            state.dnsmasq_pid = None;
        }
        Ok(false) => {
            debug!(
                pid,
                "owned dnsmasq already exited; nothing with that PID was signalled"
            );
            state.dnsmasq_pid = None;
        }
        Err(err) => warn!(%err, pid, "could not stop dnsmasq"),
    }
}

fn remove_owned_rules(state: &mut NetState, host: &mut dyn NetHost) {
    let tag = state.rule_tag.clone();
    for index in state.owned_rules.clone() {
        let rule = &FIREWALL_RULES[index];
        if let Err(err) = delete_own_copies(host, rule, &tag) {
            warn!(err = %format!("{err:#}"), "could not remove firewall rule; retrying later");
            continue;
        }
        // Forget the rule only once iptables confirms it is gone.
        match iptables(host, &rule.args("-C", &tag)) {
            RuleProbe::Absent => {
                state.owned_rules.remove(&index);
            }
            probe => warn!(
                chain = rule.chain,
                ?probe,
                "could not confirm firewall rule removal; retrying later"
            ),
        }
    }
}

/// Restores the forwarding value found before this process enabled it, unless someone changed
/// it again in the meantime.
fn restore_forwarding(state: &mut NetState, host: &mut dyn NetHost) {
    let Some(previous) = state.forward_before.take() else {
        return;
    };
    match host.read_file(IP_FORWARD_PATH) {
        Ok(current) if current.trim() == "1" => match host.write_file(IP_FORWARD_PATH, &previous) {
            Ok(()) => info!(value = %previous, "restored net.ipv4.ip_forward"),
            Err(err) => {
                warn!(%err, "could not restore net.ipv4.ip_forward");
                state.forward_before = Some(previous);
            }
        },
        Ok(current) => debug!(
            current = %current.trim(),
            "net.ipv4.ip_forward was changed by someone else; leaving it"
        ),
        Err(err) => {
            warn!(%err, "could not read net.ipv4.ip_forward");
            state.forward_before = Some(previous);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Per-instance veth
// ---------------------------------------------------------------------------------------------

/// Deletes the veth this process created for a slot, if any, after confirming its identity.
/// The record is kept when deletion fails, so a later call retries.
fn release_owned_veth(state: &mut NetState, host: &mut dyn NetHost, slot: u16) -> Result<()> {
    let Some(link) = state.owned_veths.get(&slot).cloned() else {
        return Ok(());
    };
    let outcome = delete_owned_link(host, &link)?;
    debug!(veth = %link.name, ?outcome, "released host veth");
    state.owned_veths.remove(&slot);
    Ok(())
}

fn setup_veth(
    state: &mut NetState,
    host: &mut dyn NetHost,
    instance_slot: u16,
    container_pid: u32,
    ip_address: &str,
    mac_address: &str,
) -> Result<()> {
    let host_veth = host_veth_name(instance_slot);
    let peer_veth = peer_veth_name(instance_slot);

    // A veth this process created earlier for the slot is replaced. Any other interface with
    // these names may belong to a running guest or to someone else, so the attach fails.
    release_owned_veth(state, host, instance_slot)
        .with_context(|| format!("previous interface {host_veth} could not be removed"))?;
    for name in [&host_veth, &peer_veth] {
        if link_index(host, name)?.is_some() {
            anyhow::bail!(
                "interface {name} already exists and was not created by this daemon; refusing to replace it"
            );
        }
    }

    run_checked(
        host,
        "ip",
        &[
            "link", "add", &host_veth, "type", "veth", "peer", "name", &peer_veth,
        ],
    )?;
    let owned = confirm_created_link(host, &host_veth)?;
    state.owned_veths.insert(instance_slot, owned);

    run_checked(
        host,
        "ip",
        &["link", "set", &host_veth, "master", BRIDGE_NAME],
    )?;
    run_checked(host, "ip", &["link", "set", &host_veth, "up"])?;

    let pid_str = container_pid.to_string();
    run_checked(host, "ip", &["link", "set", &peer_veth, "netns", &pid_str])?;

    // Configure the interface inside the container netns.
    let cidr = format!("{ip_address}/24");
    let nsenter = |host: &mut dyn NetHost, args: &[&str]| {
        let mut full = vec!["-t", pid_str.as_str(), "-n", "ip"];
        full.extend_from_slice(args);
        run_checked(host, "nsenter", &full)
    };
    nsenter(host, &["link", "set", "lo", "up"])?;
    nsenter(host, &["link", "set", &peer_veth, "name", "eth0"])?;
    nsenter(host, &["link", "set", "eth0", "address", mac_address])?;
    nsenter(host, &["addr", "add", &cidr, "dev", "eth0"])?;
    nsenter(host, &["link", "set", "eth0", "up"])?;
    nsenter(host, &["route", "add", "default", "via", BRIDGE_GATEWAY])?;
    Ok(())
}

fn run_checked(host: &mut dyn NetHost, program: &str, args: &[&str]) -> Result<CmdOutput> {
    let out = host
        .run(program, args)
        .with_context(|| format!("failed to run `{program} {}`", args.join(" ")))?;
    if !out.success {
        anyhow::bail!(
            "`{program} {}` failed: {}",
            args.join(" "),
            out.stderr.trim()
        );
    }
    Ok(out)
}
