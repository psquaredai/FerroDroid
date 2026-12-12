use anyhow::{Context, Result};
use std::process::Command;
use std::sync::Mutex;
use tracing::{debug, info, warn};

const BRIDGE_NAME: &str = "ferro0";
const BRIDGE_CIDR: &str = "10.177.0.1/24";

/// Serializes bridge, firewall and dnsmasq setup so concurrent starts never race on
/// creating `ferro0` (one of them would otherwise fail with "File exists").
static BRIDGE_SETUP: Mutex<()> = Mutex::new(());

/// Host side of the veth pair for a network slot (at most 11 bytes, below IFNAMSIZ).
pub fn host_veth_name(instance_slot: u16) -> String {
    format!("vethfd{instance_slot}")
}

fn peer_veth_name(instance_slot: u16) -> String {
    format!("eth0fd{instance_slot}")
}

/// Ensures the host bridge `ferro0` exists with IP `10.177.0.1/24` and IPv4 forwarding enabled.
pub fn ensure_host_bridge() -> Result<()> {
    let _setup = BRIDGE_SETUP
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let exists = Command::new("ip")
        .args(["link", "show", BRIDGE_NAME])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if !exists {
        run_ip(&["link", "add", "name", BRIDGE_NAME, "type", "bridge"])?;
        run_ip(&["addr", "add", BRIDGE_CIDR, "dev", BRIDGE_NAME])?;
        run_ip(&["link", "set", BRIDGE_NAME, "up"])?;
        info!(
            bridge = BRIDGE_NAME,
            cidr = BRIDGE_CIDR,
            "created host bridge"
        );
    }

    // Enable IPv4 forwarding, NAT masquerade, and FORWARD accept rules so Android apps
    // (Play Store, games) have full internet access through `ferro0`.
    if let Err(err) = std::fs::write("/proc/sys/net/ipv4/ip_forward", "1") {
        warn!(%err, "failed to enable net.ipv4.ip_forward");
    }
    ensure_iptables(
        &[
            "-t",
            "nat",
            "-C",
            "POSTROUTING",
            "-s",
            "10.177.0.0/24",
            "!",
            "-o",
            BRIDGE_NAME,
            "-j",
            "MASQUERADE",
        ],
        &[
            "-t",
            "nat",
            "-A",
            "POSTROUTING",
            "-s",
            "10.177.0.0/24",
            "!",
            "-o",
            BRIDGE_NAME,
            "-j",
            "MASQUERADE",
        ],
    );
    // Always place bridge rules at the very top of INPUT/FORWARD (removing any stale
    // lower-priority copy first) so host firewalls like `ufw` never drop DHCP/DNS/HTTPS NAT!
    ensure_iptables_top(
        "INPUT",
        &[
            "-i",
            BRIDGE_NAME,
            "-p",
            "udp",
            "--dport",
            "67",
            "-j",
            "ACCEPT",
        ],
    );
    ensure_iptables_top(
        "INPUT",
        &[
            "-i",
            BRIDGE_NAME,
            "-p",
            "udp",
            "--dport",
            "53",
            "-j",
            "ACCEPT",
        ],
    );
    ensure_iptables_top(
        "INPUT",
        &[
            "-i",
            BRIDGE_NAME,
            "-p",
            "tcp",
            "--dport",
            "53",
            "-j",
            "ACCEPT",
        ],
    );
    ensure_iptables_top("FORWARD", &["-i", BRIDGE_NAME, "-j", "ACCEPT"]);
    ensure_iptables_top("FORWARD", &["-o", BRIDGE_NAME, "-j", "ACCEPT"]);

    // Start a lightweight `dnsmasq` DHCP + DNS server bound exclusively to `ferro0`
    // so Android's EthernetTracker automatically receives IPv4 + DNS + "Connected" status!
    ensure_bridge_dnsmasq();

    Ok(())
}

fn ensure_iptables(check_args: &[&str], add_args: &[&str]) {
    let exists = Command::new("iptables")
        .args(check_args)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !exists {
        let _ = Command::new("iptables").args(add_args).status();
    }
}

/// Ensures an iptables rule is positioned at index 1 of `chain` (above `ufw-*` chains),
/// even if an older rule already existed near the bottom of the chain.
fn ensure_iptables_top(chain: &str, rule_args: &[&str]) {
    let mut del_args = Vec::with_capacity(rule_args.len() + 2);
    del_args.push("-D");
    del_args.push(chain);
    del_args.extend_from_slice(rule_args);
    while Command::new("iptables")
        .args(&del_args)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
    {}

    let mut ins_args = Vec::with_capacity(rule_args.len() + 3);
    ins_args.push("-I");
    ins_args.push(chain);
    ins_args.push("1");
    ins_args.extend_from_slice(rule_args);
    let _ = Command::new("iptables").args(&ins_args).status();
}

fn ensure_bridge_dnsmasq() {
    let pid_file = "/run/ferrodroid/dnsmasq.pid";
    if let Ok(pid_str) = std::fs::read_to_string(pid_file) {
        let pid = pid_str.trim();
        if !pid.is_empty() && std::path::Path::new(&format!("/proc/{pid}")).exists() {
            return;
        }
    }

    let status = Command::new("dnsmasq")
        .args([
            "--conf-file=/dev/null",
            "--no-hosts",
            "--bind-interfaces",
            "--except-interface=lo",
            "--interface=ferro0",
            "--listen-address=10.177.0.1",
            "--dhcp-range=10.177.0.10,10.177.0.240,255.255.255.0,12h",
            "--dhcp-option=3,10.177.0.1",
            "--dhcp-option=6,1.1.1.1,8.8.8.8",
            "--dhcp-leasefile=/run/ferrodroid/dnsmasq.leases",
            "--pid-file=/run/ferrodroid/dnsmasq.pid",
        ])
        .status();

    match status {
        Ok(s) if s.success() => info!("started dnsmasq DHCP/DNS server on ferro0"),
        Ok(s) => warn!(code = ?s.code(), "dnsmasq exited with non-zero status"),
        Err(err) => {
            warn!(%err, "could not start dnsmasq (install dnsmasq for automatic Android DHCP)")
        }
    }
}

/// Attaches a container process's network namespace to `ferro0` via a veth pair,
/// assigns its deterministic IP (`10.177.0.<slot+2>/24`), MAC, and default gateway.
///
/// The caller owns the slot exclusively. If any step fails, the partially created veth pair
/// is deleted again before the error is returned, so no host interface is left behind.
pub fn attach_instance_network(
    instance_slot: u16,
    container_pid: u32,
    ip_address: &str,
    mac_address: &str,
) -> Result<()> {
    ensure_host_bridge()?;

    let host_veth = host_veth_name(instance_slot);
    let peer_veth = peer_veth_name(instance_slot);

    // Remove a stale veth from a previous crash. The slot is reserved for this instance.
    cleanup_instance_network(instance_slot)
        .with_context(|| format!("stale interface {host_veth} could not be removed"))?;

    run_ip(&[
        "link", "add", &host_veth, "type", "veth", "peer", "name", &peer_veth,
    ])?;

    let configured = configure_veth_pair(
        container_pid,
        &host_veth,
        &peer_veth,
        ip_address,
        mac_address,
    );
    if let Err(err) = configured {
        if let Err(cleanup_err) = cleanup_instance_network(instance_slot) {
            warn!(%cleanup_err, veth = %host_veth, "could not remove partially configured veth");
        }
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

fn configure_veth_pair(
    container_pid: u32,
    host_veth: &str,
    peer_veth: &str,
    ip_address: &str,
    mac_address: &str,
) -> Result<()> {
    run_ip(&["link", "set", host_veth, "master", BRIDGE_NAME])?;
    run_ip(&["link", "set", host_veth, "up"])?;

    let pid_str = container_pid.to_string();
    run_ip(&["link", "set", peer_veth, "netns", &pid_str])?;

    // Configure interface inside container netns using `nsenter`.
    let cidr = format!("{ip_address}/24");
    run_nsenter_ip(container_pid, &["link", "set", "lo", "up"])?;
    run_nsenter_ip(container_pid, &["link", "set", peer_veth, "name", "eth0"])?;
    run_nsenter_ip(
        container_pid,
        &["link", "set", "eth0", "address", mac_address],
    )?;
    run_nsenter_ip(container_pid, &["addr", "add", &cidr, "dev", "eth0"])?;
    run_nsenter_ip(container_pid, &["link", "set", "eth0", "up"])?;
    run_nsenter_ip(
        container_pid,
        &["route", "add", "default", "via", "10.177.0.1"],
    )?;
    Ok(())
}

/// Deletes the host veth of a slot (which also removes its peer). An interface that does not
/// exist counts as success: it disappears on its own when the container netns is destroyed.
pub fn cleanup_instance_network(instance_slot: u16) -> Result<()> {
    let host_veth = host_veth_name(instance_slot);
    let output = Command::new("ip")
        .args(["link", "del", &host_veth])
        .output()
        .with_context(|| format!("failed to run `ip link del {host_veth}`"))?;
    if output.status.success() {
        debug!(veth = host_veth, "cleaned up host veth");
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if is_missing_link_error(&stderr) {
        return Ok(());
    }
    anyhow::bail!("`ip link del {host_veth}` failed: {}", stderr.trim())
}

/// Recognizes iproute2's messages for a link that does not exist.
pub fn is_missing_link_error(stderr: &str) -> bool {
    stderr.contains("Cannot find device") || stderr.contains("does not exist")
}

fn run_ip(args: &[&str]) -> Result<()> {
    let output = Command::new("ip")
        .args(args)
        .output()
        .with_context(|| format!("failed to run `ip {}`", args.join(" ")))?;
    if !output.status.success() {
        anyhow::bail!(
            "`ip {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn run_nsenter_ip(pid: u32, args: &[&str]) -> Result<()> {
    let mut cmd = Command::new("nsenter");
    cmd.args(["-t", &pid.to_string(), "-n", "ip"]).args(args);
    let output = cmd
        .output()
        .with_context(|| format!("failed to run `nsenter -n ip {}`", args.join(" ")))?;
    if !output.status.success() {
        anyhow::bail!(
            "`nsenter -n ip {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn veth_names_fit_ifnamsiz_for_every_slot() {
        // IFNAMSIZ is 16 including the trailing NUL.
        assert!(host_veth_name(u16::MAX).len() <= 15);
        assert!(peer_veth_name(u16::MAX).len() <= 15);
        assert_eq!(host_veth_name(3), "vethfd3");
    }

    #[test]
    fn classifies_missing_link_errors() {
        assert!(is_missing_link_error("Cannot find device \"vethfd3\"\n"));
        assert!(is_missing_link_error(
            "RTNETLINK answers: Device does not exist"
        ));
        assert!(!is_missing_link_error(
            "RTNETLINK answers: Operation not permitted"
        ));
    }
}
