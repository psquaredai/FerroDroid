use super::fake::{FakeHost, FakeLink, LinkKind};
use super::*;

const PID: u32 = 4242;
const MAC: &str = "02:00:00:00:00:03";
const TAG: &str = "ferrodroid-4242-test";

fn network() -> HostNetwork {
    HostNetwork::new(TAG.to_string())
}

fn attach(net: &HostNetwork, host: &mut FakeHost, slot: u16) -> Result<()> {
    let ip = format!("10.177.0.{}", slot + 2);
    net.attach(host, slot, PID + u32::from(slot), &ip, MAC)
}

type Snapshot = (
    Vec<(String, u32)>,
    BTreeMap<String, Vec<String>>,
    String,
    Vec<u32>,
);

/// Links with their indexes, non-empty chains, forwarding and running processes.
fn snapshot(host: &FakeHost) -> Snapshot {
    let links = host
        .links
        .iter()
        .map(|(name, link)| (name.clone(), link.index))
        .collect();
    let rules = host
        .rules
        .keys()
        .map(|(table, chain)| (format!("{table}/{chain}"), host.rule_list(table, chain)))
        .filter(|(_, rules)| !rules.is_empty())
        .collect();
    let processes = host.processes.keys().copied().collect();
    (links, rules, host.forwarding().to_string(), processes)
}

fn assert_shared_state_present(host: &FakeHost) {
    assert!(host.links.contains_key(BRIDGE_NAME), "bridge missing");
    assert_eq!(host.forwarding(), "1");
    assert_eq!(host.rules_tagged(TAG), FIREWALL_RULES.len());
    assert_eq!(host.dnsmasq_pids().len(), 1);
}

fn ran_delete_of(host: &FakeHost, name: &str) -> bool {
    host.log
        .iter()
        .any(|entry| entry == &format!("ip link del {name}"))
}

#[test]
fn veth_names_fit_ifnamsiz_for_every_slot() {
    // IFNAMSIZ is 16 including the trailing NUL.
    assert!(host_veth_name(u16::MAX).len() <= 15);
    assert!(peer_veth_name(u16::MAX).len() <= 15);
    assert_eq!(host_veth_name(3), "vethfd3");
}

#[test]
fn classifies_missing_link_and_rule_errors() {
    assert!(is_missing_link_error("Cannot find device \"vethfd3\"\n"));
    assert!(is_missing_link_error(
        "RTNETLINK answers: Device does not exist"
    ));
    assert!(!is_missing_link_error(
        "RTNETLINK answers: Operation not permitted"
    ));
    assert!(is_missing_rule_error(
        "iptables: Bad rule (does a matching rule exist in that chain?).\n"
    ));
    assert!(!is_missing_rule_error(
        "Another app is currently holding the xtables lock. Perhaps you want to use the -w option?"
    ));
    assert!(!is_missing_rule_error(
        "iptables v1.8.10 (legacy): Couldn't load match `comment'"
    ));
}

#[test]
fn rule_tags_are_unique_per_process() {
    let tag = process_rule_tag();
    assert!(tag.starts_with(&format!("ferrodroid-{}-", std::process::id())));
    assert_ne!(tag, RULE_TAG_PREFIX);
    assert!(tag.len() < 64, "iptables comments are limited to 255 bytes");
}

#[test]
fn recognizes_only_ferrodroid_dnsmasq() {
    let ours = ["dnsmasq"]
        .iter()
        .chain(DNSMASQ_ARGS)
        .copied()
        .collect::<Vec<_>>()
        .join("\0");
    assert!(is_ferrodroid_dnsmasq_cmdline(&ours));
    assert!(is_ferrodroid_dnsmasq_cmdline(&format!("/usr/bin/{ours}\0")));
    assert!(!is_ferrodroid_dnsmasq_cmdline(
        "dnsmasq\0--interface=virbr0\0--pid-file=/run/libvirt/network/default.pid\0"
    ));
    assert!(!is_ferrodroid_dnsmasq_cmdline(&format!(
        "sleep\0{DNSMASQ_PID_FILE_ARG}\0{DNSMASQ_INTERFACE_ARG}\0"
    )));
    assert!(!is_ferrodroid_dnsmasq_cmdline(""));
}

#[test]
fn parses_link_lines() {
    assert_eq!(
        parse_link_line("7: vethfd3@if6: <BROADCAST,UP> mtu 1500 master ferro0"),
        Some((7, "vethfd3".to_string()))
    );
    assert_eq!(
        parse_link_line("9: tap0: <BROADCAST> mtu 1500"),
        Some((9, "tap0".to_string()))
    );
    assert_eq!(parse_link_line(""), None);
    assert_eq!(parse_link_line("garbage"), None);
    assert_eq!(parse_link_line("x: tap0: <BROADCAST>"), None);
    assert_eq!(parse_link_line("9: tap0"), None);
}

#[test]
fn last_detach_restores_the_host_and_keeps_preexisting_state() {
    let net = network();
    let mut host = FakeHost::new();
    let before = snapshot(&host);

    attach(&net, &mut host, 3).unwrap();
    assert_shared_state_present(&host);
    assert_eq!(host.links["vethfd3"].master.as_deref(), Some(BRIDGE_NAME));
    assert!(
        !host.links.contains_key("eth0fd3"),
        "peer must move to the netns"
    );
    // Bridge rules sit above the host firewall; the unrelated rule is untouched.
    let input = host.rule_list("filter", "INPUT");
    assert!(input[0].contains(TAG));
    assert_eq!(input.last().unwrap(), "-j ufw-before-input");

    net.detach(&mut host, 3).unwrap();
    assert_eq!(snapshot(&host), before);
    assert_eq!(host.terminated.len(), 1);
    let state = net.lock();
    assert!(state.active_slots.is_empty() && state.owned_veths.is_empty());
    assert!(!state.owns_shared_state());
}

#[test]
fn shared_state_stays_until_the_last_guest_detaches() {
    let net = network();
    let mut host = FakeHost::new();
    let before = snapshot(&host);

    attach(&net, &mut host, 3).unwrap();
    attach(&net, &mut host, 4).unwrap();
    // The second start reuses the running dnsmasq and does not duplicate rules.
    assert_shared_state_present(&host);

    net.detach(&mut host, 3).unwrap();
    assert_shared_state_present(&host);
    assert!(!host.links.contains_key("vethfd3"));
    assert_eq!(host.links["vethfd4"].master.as_deref(), Some(BRIDGE_NAME));
    assert!(host.terminated.is_empty());

    net.detach(&mut host, 4).unwrap();
    assert_eq!(snapshot(&host), before);
}

#[test]
fn preexisting_bridge_forwarding_and_dnsmasq_are_never_removed() {
    let net = network();
    let mut host = FakeHost::new();
    let mut bridge = FakeLink::new(LinkKind::Bridge);
    bridge.addrs.push(BRIDGE_CIDR.into());
    host.insert_link(BRIDGE_NAME, bridge);
    host.files.insert(IP_FORWARD_PATH.into(), "1\n".into());
    let mut cmdline = vec!["/usr/bin/dnsmasq"];
    cmdline.extend_from_slice(DNSMASQ_ARGS);
    let old_dnsmasq = host.spawn_process(&cmdline);
    host.files
        .insert(DNSMASQ_PID_FILE.into(), format!("{old_dnsmasq}\n"));
    // An identical untagged rule, for example from the administrator or an older build.
    host.add_rule("filter", "FORWARD", "-i ferro0 -j ACCEPT");
    let before = snapshot(&host);

    attach(&net, &mut host, 3).unwrap();
    assert!(!host.ran("ip link add name"));
    assert!(!host.ran("write"));
    assert!(!host.ran("dnsmasq"));

    net.detach(&mut host, 3).unwrap();
    assert_eq!(snapshot(&host), before);
    assert!(host.terminated.is_empty());
}

#[test]
fn preexisting_tagged_rules_are_never_adopted_or_removed() {
    let net = network();
    let mut host = FakeHost::new();
    // Same rules left by an earlier daemon (old fixed tag and an older per-process tag).
    for tag in ["ferrodroid", "ferrodroid-17-abc"] {
        for rule in FIREWALL_RULES {
            let spec = rule.args("-A", tag)[4..].join(" ");
            host.add_rule(rule.table, rule.chain, &spec);
        }
    }
    let before = snapshot(&host);

    attach(&net, &mut host, 3).unwrap();
    assert_eq!(host.rules_tagged("ferrodroid"), FIREWALL_RULES.len());
    assert_eq!(host.rules_tagged("ferrodroid-17-abc"), FIREWALL_RULES.len());
    assert_eq!(host.rules_tagged(TAG), FIREWALL_RULES.len());

    net.detach(&mut host, 3).unwrap();
    assert_eq!(snapshot(&host), before);
}

#[test]
fn failed_bridge_configuration_removes_the_new_bridge() {
    let net = network();
    let mut host = FakeHost::new();
    host.fail_on("ip addr add 10.177.0.1/24 dev ferro0");
    let before = snapshot(&host);

    let err = attach(&net, &mut host, 3).unwrap_err();
    assert!(format!("{err:#}").contains("failed to configure bridge ferro0"));
    assert_eq!(snapshot(&host), before);
    assert!(!host.ran("ip link add vethfd3"));
    assert!(!host.ran("iptables"));
    assert!(!host.ran("dnsmasq"));
    let state = net.lock();
    assert!(!state.owns_shared_state() && state.active_slots.is_empty());
}

#[test]
fn failed_bridge_creation_deletes_nothing() {
    let net = network();
    let mut host = FakeHost::new();
    host.fail_on("ip link add name ferro0");
    let before = snapshot(&host);

    attach(&net, &mut host, 3).unwrap_err();
    net.detach(&mut host, 3).unwrap();
    assert_eq!(snapshot(&host), before);
    assert!(!host.ran("ip link del"));
}

#[test]
fn unconfirmed_bridge_identity_is_left_in_place() {
    let net = network();
    let mut host = FakeHost::new();
    host.output_overrides
        .push(("ip -o link show dev ferro0".into(), "garbage\n".into()));

    // Malformed output is never mistaken for a missing bridge.
    attach(&net, &mut host, 3).unwrap_err();
    assert!(!host.ran("ip link add"));
    assert!(!net.lock().owns_shared_state());
}

#[test]
fn failed_veth_setup_of_the_only_guest_rolls_back_shared_state() {
    let net = network();
    let mut host = FakeHost::new();
    host.fail_on("nsenter -t 4245 -n ip addr add");
    let before = snapshot(&host);

    attach(&net, &mut host, 3).unwrap_err();
    assert_eq!(snapshot(&host), before);
    assert!(!net.lock().owns_shared_state());

    // Container teardown still releases the slot; that is a harmless no-op.
    host.log.clear();
    net.detach(&mut host, 3).unwrap();
    assert_eq!(snapshot(&host), before);
    assert!(!host.ran("ip link del"));
}

#[test]
fn failed_veth_setup_keeps_state_used_by_another_guest() {
    let net = network();
    let mut host = FakeHost::new();
    attach(&net, &mut host, 3).unwrap();

    host.fail_on("ip link set eth0fd4 netns");
    attach(&net, &mut host, 4).unwrap_err();
    assert!(!host.links.contains_key("vethfd4"));
    assert!(!host.links.contains_key("eth0fd4"));
    assert_shared_state_present(&host);
    assert_eq!(host.links["vethfd3"].master.as_deref(), Some(BRIDGE_NAME));
    assert_eq!(net.lock().active_slots, BTreeSet::from([3]));
}

#[test]
fn existing_veth_names_are_refused_and_never_deleted() {
    for name in ["vethfd3", "eth0fd3"] {
        let net = network();
        let mut host = FakeHost::new();
        // For example the veth of a guest still running from an earlier daemon.
        let foreign = host.insert_link(name, FakeLink::new(LinkKind::Other));
        let before = snapshot(&host);

        let err = attach(&net, &mut host, 3).unwrap_err();
        assert!(format!("{err:#}").contains("refusing to replace"));
        // Container teardown calls detach after the failed attach.
        net.detach(&mut host, 3).unwrap();

        assert_eq!(host.links[name].index, foreign);
        assert!(!ran_delete_of(&host, name));
        assert!(!host.ran("ip link add vethfd3"));
        assert_eq!(snapshot(&host), before);
    }
}

#[test]
fn veth_creation_race_deletes_nothing() {
    let net = network();
    let mut host = FakeHost::new();
    // Someone creates the name between the collision check and `ip link add`.
    host.fail_on("ip link add vethfd3");

    attach(&net, &mut host, 3).unwrap_err();
    net.detach(&mut host, 3).unwrap();
    assert!(!ran_delete_of(&host, "vethfd3"));
    assert!(net.lock().owned_veths.is_empty());
}

#[test]
fn replaced_veth_is_not_deleted_on_detach() {
    let net = network();
    let mut host = FakeHost::new();
    attach(&net, &mut host, 3).unwrap();
    // The guest's netns went away, taking the veth, and someone reused the name.
    host.links.remove("vethfd3");
    let foreign = host.insert_link("vethfd3", FakeLink::new(LinkKind::Other));

    net.detach(&mut host, 3).unwrap();
    assert_eq!(host.links["vethfd3"].index, foreign);
    assert!(!ran_delete_of(&host, "vethfd3"));
    assert!(net.lock().owned_veths.is_empty());
    // The shared state was still released.
    assert!(!host.links.contains_key(BRIDGE_NAME));
}

#[test]
fn replaced_bridge_is_not_deleted() {
    let net = network();
    let mut host = FakeHost::new();
    attach(&net, &mut host, 3).unwrap();
    // Someone deletes ferro0 and creates their own bridge under the same name.
    host.links.remove(BRIDGE_NAME);
    host.links.get_mut("vethfd3").unwrap().master = None;
    let foreign = host.insert_link(BRIDGE_NAME, FakeLink::new(LinkKind::Bridge));

    net.detach(&mut host, 3).unwrap();
    assert_eq!(host.links[BRIDGE_NAME].index, foreign);
    assert!(!ran_delete_of(&host, BRIDGE_NAME));
    assert!(!net.lock().owns_shared_state());
}

#[test]
fn bridge_replaced_between_guests_is_not_owned() {
    let net = network();
    let mut host = FakeHost::new();
    attach(&net, &mut host, 3).unwrap();
    net.detach(&mut host, 3).unwrap();
    let foreign = host.insert_link(BRIDGE_NAME, FakeLink::new(LinkKind::Bridge));

    attach(&net, &mut host, 4).unwrap();
    assert!(net.lock().bridge.is_none());
    net.detach(&mut host, 4).unwrap();
    assert_eq!(host.links[BRIDGE_NAME].index, foreign);
}

#[test]
fn foreign_bridge_ports_keep_shared_state_until_they_leave() {
    let net = network();
    let mut host = FakeHost::new();
    let before = snapshot(&host);
    attach(&net, &mut host, 3).unwrap();

    // An orphaned guest of an earlier daemon or a user interface on the bridge.
    let mut tap = FakeLink::new(LinkKind::Other);
    tap.master = Some(BRIDGE_NAME.into());
    host.insert_link("tap0", tap);

    net.detach(&mut host, 3).unwrap();
    assert_shared_state_present(&host);
    assert!(net.lock().owns_shared_state());

    // Once it leaves, the next release (here a repeated stop) cleans up.
    host.links.remove("tap0");
    net.detach(&mut host, 3).unwrap();
    assert_eq!(snapshot(&host), before);
}

#[test]
fn failed_or_malformed_port_listing_keeps_shared_state() {
    let net = network();
    let mut host = FakeHost::new();
    let before = snapshot(&host);
    attach(&net, &mut host, 3).unwrap();

    host.fail_on("ip -o link show master");
    net.detach(&mut host, 3).unwrap();
    assert!(!host.links.contains_key("vethfd3"));
    assert_shared_state_present(&host);

    host.failures.clear();
    host.output_overrides.push((
        "ip -o link show master".into(),
        "unparseable port listing\n".into(),
    ));
    net.detach(&mut host, 3).unwrap();
    assert_shared_state_present(&host);

    host.output_overrides.clear();
    net.detach(&mut host, 3).unwrap();
    assert_eq!(snapshot(&host), before);
}

#[test]
fn failed_veth_removal_keeps_slot_and_shared_state() {
    let net = network();
    let mut host = FakeHost::new();
    let before = snapshot(&host);
    attach(&net, &mut host, 3).unwrap();
    host.fail_on("ip link del vethfd3");

    assert!(net.detach(&mut host, 3).is_err());
    assert_shared_state_present(&host);
    assert_eq!(net.lock().active_slots, BTreeSet::from([3]));
    assert!(net.lock().owned_veths.contains_key(&3));

    host.failures.clear();
    net.detach(&mut host, 3).unwrap();
    assert_eq!(snapshot(&host), before);
}

#[test]
fn own_veth_left_by_a_failed_stop_is_replaced_on_attach() {
    let net = network();
    let mut host = FakeHost::new();
    attach(&net, &mut host, 3).unwrap();
    host.fail_on("ip link del vethfd3");
    net.detach(&mut host, 3).unwrap_err();
    host.failures.clear();

    attach(&net, &mut host, 3).unwrap();
    let index = host.links["vethfd3"].index;
    assert_eq!(net.lock().owned_veths[&3].index, index);
}

#[test]
fn recycled_dnsmasq_pid_is_not_signalled() {
    let net = network();
    let mut host = FakeHost::new();
    attach(&net, &mut host, 3).unwrap();
    let pid = host.dnsmasq_pids()[0];
    // dnsmasq died and an unrelated process got its PID.
    host.processes.insert(pid, "sleep\0infinity\0".into());

    net.detach(&mut host, 3).unwrap();
    assert!(host.terminated.is_empty());
    assert_eq!(host.processes[&pid], "sleep\0infinity\0");
    assert!(!net.lock().owns_shared_state());
}

#[test]
fn restarted_dnsmasq_is_owned_again() {
    let net = network();
    let mut host = FakeHost::new();
    attach(&net, &mut host, 3).unwrap();
    let first = host.dnsmasq_pids()[0];
    host.processes.remove(&first);

    attach(&net, &mut host, 4).unwrap();
    let second = host.dnsmasq_pids()[0];
    assert_ne!(first, second);

    net.detach(&mut host, 3).unwrap();
    net.detach(&mut host, 4).unwrap();
    assert_eq!(host.terminated, vec![second]);
}

#[test]
fn forwarding_changed_by_someone_else_is_left_alone() {
    let net = network();
    let mut host = FakeHost::new();
    attach(&net, &mut host, 3).unwrap();
    host.files.insert(IP_FORWARD_PATH.into(), "0\n".into());
    host.log.clear();

    net.detach(&mut host, 3).unwrap();
    assert!(!host.ran("write"));
    assert_eq!(host.forwarding(), "0");
}

#[test]
fn failed_forwarding_restore_is_retried() {
    let net = network();
    let mut host = FakeHost::new();
    attach(&net, &mut host, 3).unwrap();
    host.fail_on("write /proc/sys/net/ipv4/ip_forward 0");

    net.detach(&mut host, 3).unwrap();
    assert_eq!(host.forwarding(), "1");
    assert!(!host.links.contains_key(BRIDGE_NAME));
    assert!(net.lock().owns_shared_state());

    host.failures.clear();
    net.detach(&mut host, 3).unwrap();
    assert_eq!(host.forwarding(), "0");
    assert!(!net.lock().owns_shared_state());
}

#[test]
fn iptables_errors_keep_rules_recorded_for_a_retry() {
    let net = network();
    let mut host = FakeHost::new();
    let before = snapshot(&host);
    attach(&net, &mut host, 3).unwrap();

    // A held xtables lock is not the same as an absent rule.
    host.fail_on("iptables -t filter -D");
    net.detach(&mut host, 3).unwrap();
    assert_eq!(host.rules_tagged(TAG), 5);
    assert_eq!(net.lock().owned_rules.len(), 5);

    host.failures.clear();
    host.fail_on("iptables -t filter -C");
    net.detach(&mut host, 3).unwrap();
    // The filter rules were deleted, but their absence is unconfirmed, so they stay recorded.
    assert_eq!(host.rules_tagged(TAG), 0);
    assert_eq!(net.lock().owned_rules, BTreeSet::from([1, 2, 3, 4, 5]));

    host.failures.clear();
    net.detach(&mut host, 3).unwrap();
    assert!(!net.lock().owns_shared_state());
    assert_eq!(snapshot(&host), before);
}

#[test]
fn unknown_check_result_does_not_add_a_duplicate() {
    let net = network();
    let mut host = FakeHost::new();
    attach(&net, &mut host, 3).unwrap();
    host.fail_on("iptables -t nat -C");

    attach(&net, &mut host, 4).unwrap();
    assert_eq!(
        host.rule_list("nat", "POSTROUTING")
            .iter()
            .filter(|rule| rule.contains(TAG))
            .count(),
        1
    );
}

#[test]
fn missing_comment_match_installs_no_rules() {
    let net = network();
    let mut host = FakeHost::new();
    host.comment_match_missing = true;
    let before = snapshot(&host);

    attach(&net, &mut host, 3).unwrap();
    // No permanent untagged fallback rules are written.
    assert_eq!(snapshot(&host).1, before.1);
    assert!(net.lock().owned_rules.is_empty());

    net.detach(&mut host, 3).unwrap();
    assert_eq!(snapshot(&host), before);
}

#[test]
fn tagged_rules_are_moved_to_the_top_without_duplicates() {
    let net = network();
    let mut host = FakeHost::new();
    attach(&net, &mut host, 3).unwrap();
    // A firewall reload inserts its own rule above ours.
    host.chain("filter", "FORWARD")
        .insert(0, vec!["-j".into(), "ufw-reload".into()]);

    attach(&net, &mut host, 4).unwrap();
    let forward = host.rule_list("filter", "FORWARD");
    assert_eq!(forward.len(), 4);
    assert!(forward[0].contains(TAG) && forward[1].contains(TAG));
    assert_eq!(forward[2], "-j ufw-reload");
    assert_eq!(host.rules_tagged(TAG), FIREWALL_RULES.len());
}

#[test]
fn missing_iptables_and_dnsmasq_do_not_block_networking_or_cleanup() {
    let net = network();
    let mut host = FakeHost::new();
    host.missing_programs = vec!["iptables".into(), "dnsmasq".into()];
    let before = snapshot(&host);

    attach(&net, &mut host, 3).unwrap();
    assert!(host.links.contains_key("vethfd3"));
    net.detach(&mut host, 3).unwrap();
    assert_eq!(snapshot(&host), before);
}

#[test]
fn rule_arguments_place_the_tag_before_the_target() {
    assert_eq!(
        FIREWALL_RULES[0].args("-A", TAG).join(" "),
        "-t nat -A POSTROUTING -s 10.177.0.0/24 ! -o ferro0 -m comment --comment ferrodroid-4242-test -j MASQUERADE"
    );
    assert_eq!(
        FIREWALL_RULES[4].args("-I", TAG).join(" "),
        "-t filter -I FORWARD 1 -i ferro0 -m comment --comment ferrodroid-4242-test -j ACCEPT"
    );
}
