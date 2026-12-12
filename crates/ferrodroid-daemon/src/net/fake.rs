//! Simulated host for unprivileged network tests. It models links, firewall rules, a few files
//! and processes, interprets the commands `net` issues and records every one of them.

use super::host::{CmdOutput, NetHost};
use std::collections::BTreeMap;
use std::io;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LinkKind {
    Bridge,
    Veth { peer: String },
    Other,
}

#[derive(Debug, Clone)]
pub(super) struct FakeLink {
    /// Interface index, assigned by [`FakeHost::insert_link`].
    pub index: u32,
    pub kind: LinkKind,
    pub master: Option<String>,
    pub addrs: Vec<String>,
    pub up: bool,
}

impl FakeLink {
    pub fn new(kind: LinkKind) -> Self {
        Self {
            index: 0,
            kind,
            master: None,
            addrs: Vec::new(),
            up: false,
        }
    }
}

pub(super) type Chain = (String, String);

#[derive(Debug, Default)]
pub(super) struct FakeHost {
    pub links: BTreeMap<String, FakeLink>,
    /// Ordered rule specs per `(table, chain)`, each as the arguments after the chain name.
    pub rules: BTreeMap<Chain, Vec<Vec<String>>>,
    pub files: BTreeMap<String, String>,
    /// Running processes by PID with their NUL-separated command line.
    pub processes: BTreeMap<u32, String>,
    pub next_pid: u32,
    /// Every command and file write, in order.
    pub log: Vec<String>,
    /// Commands starting with one of these fail with `injected failure`.
    pub failures: Vec<String>,
    /// Programs that cannot be started.
    pub missing_programs: Vec<String>,
    pub comment_match_missing: bool,
    pub terminated: Vec<u32>,
    pub next_index: u32,
    /// Commands starting with one of these succeed with the given stdout and no effect.
    pub output_overrides: Vec<(String, String)>,
}

fn ok(stdout: impl Into<String>) -> io::Result<CmdOutput> {
    Ok(CmdOutput {
        success: true,
        stdout: stdout.into(),
        stderr: String::new(),
    })
}

fn fail(stderr: impl Into<String>) -> io::Result<CmdOutput> {
    Ok(CmdOutput {
        success: false,
        stdout: String::new(),
        stderr: stderr.into(),
    })
}

fn missing(name: &str) -> io::Result<CmdOutput> {
    fail(format!("Device \"{name}\" does not exist.\n"))
}

impl FakeHost {
    /// A host with forwarding disabled, a physical uplink, Docker's bridge and an unrelated
    /// firewall rule in each chain FerroDroid uses.
    pub fn new() -> Self {
        let mut host = Self {
            next_pid: 1000,
            ..Self::default()
        };
        host.files
            .insert(super::IP_FORWARD_PATH.into(), "0\n".into());
        host.next_index = 1;
        host.insert_link("enp5s0", FakeLink::new(LinkKind::Other));
        host.insert_link("docker0", FakeLink::new(LinkKind::Bridge));
        for (table, chain, rule) in [
            ("filter", "INPUT", "-j ufw-before-input"),
            ("filter", "FORWARD", "-j ufw-before-forward"),
            (
                "nat",
                "POSTROUTING",
                "-s 172.17.0.0/16 ! -o docker0 -j MASQUERADE",
            ),
        ] {
            host.add_rule(table, chain, rule);
        }
        host
    }

    /// Adds a link with a fresh interface index and returns that index.
    pub fn insert_link(&mut self, name: &str, mut link: FakeLink) -> u32 {
        self.next_index += 1;
        link.index = self.next_index;
        self.links.insert(name.to_string(), link);
        self.next_index
    }

    /// Adds a veth pair as `ip link add` would.
    pub fn insert_veth_pair(&mut self, name: &str, peer: &str) {
        self.insert_link(
            name,
            FakeLink::new(LinkKind::Veth {
                peer: peer.to_string(),
            }),
        );
        self.insert_link(
            peer,
            FakeLink::new(LinkKind::Veth {
                peer: name.to_string(),
            }),
        );
    }

    pub fn add_rule(&mut self, table: &str, chain: &str, spec: &str) {
        self.chain(table, chain)
            .push(spec.split(' ').map(String::from).collect());
    }

    pub fn chain(&mut self, table: &str, chain: &str) -> &mut Vec<Vec<String>> {
        self.rules
            .entry((table.to_string(), chain.to_string()))
            .or_default()
    }

    pub fn rule_list(&self, table: &str, chain: &str) -> Vec<String> {
        self.rules
            .get(&(table.to_string(), chain.to_string()))
            .map(|rules| rules.iter().map(|r| r.join(" ")).collect())
            .unwrap_or_default()
    }

    /// Number of rules carrying exactly this comment.
    pub fn rules_tagged(&self, tag: &str) -> usize {
        self.rules
            .values()
            .flatten()
            .filter(|rule| rule.windows(2).any(|w| w[0] == "--comment" && w[1] == tag))
            .count()
    }

    pub fn forwarding(&self) -> &str {
        self.files[super::IP_FORWARD_PATH].trim()
    }

    pub fn spawn_process(&mut self, cmdline: &[&str]) -> u32 {
        self.next_pid += 1;
        let pid = self.next_pid;
        self.processes.insert(pid, cmdline.join("\0") + "\0");
        pid
    }

    pub fn fail_on(&mut self, prefix: &str) {
        self.failures.push(prefix.to_string());
    }

    pub fn ran(&self, prefix: &str) -> bool {
        self.log.iter().any(|entry| entry.starts_with(prefix))
    }

    pub fn dnsmasq_pids(&self) -> Vec<u32> {
        self.processes
            .iter()
            .filter(|(_, cmdline)| {
                let program = cmdline.split('\0').next().unwrap_or_default();
                program.rsplit('/').next() == Some("dnsmasq")
            })
            .map(|(&pid, _)| pid)
            .collect()
    }

    fn ip(&mut self, args: &[&str]) -> io::Result<CmdOutput> {
        match args {
            ["-o", "link", "show", "dev", name] => match self.links.get(*name) {
                Some(link) => ok(format!(
                    "{}: {name}: <BROADCAST,MULTICAST> mtu 1500 qdisc noop\n",
                    link.index
                )),
                None => missing(name),
            },
            ["-o", "link", "show", "master", bridge] => {
                if !self.links.contains_key(*bridge) {
                    return missing(bridge);
                }
                let mut out = String::new();
                for (name, link) in &self.links {
                    if link.master.as_deref() == Some(*bridge) {
                        out.push_str(&format!(
                            "{}: {name}@if9: <BROADCAST,UP> mtu 1500 master {bridge}\n",
                            link.index
                        ));
                    }
                }
                ok(out)
            }
            ["link", "add", "name", name, "type", "bridge"] => {
                if self.links.contains_key(*name) {
                    return fail("RTNETLINK answers: File exists\n");
                }
                self.insert_link(name, FakeLink::new(LinkKind::Bridge));
                ok("")
            }
            ["link", "add", name, "type", "veth", "peer", "name", peer] => {
                if self.links.contains_key(*name) || self.links.contains_key(*peer) {
                    return fail("RTNETLINK answers: File exists\n");
                }
                self.insert_veth_pair(name, peer);
                ok("")
            }
            ["link", "del", name] => {
                let Some(link) = self.links.remove(*name) else {
                    return fail(format!("Cannot find device \"{name}\"\n"));
                };
                match link.kind {
                    LinkKind::Veth { peer } => {
                        self.links.remove(&peer);
                    }
                    LinkKind::Bridge => {
                        for other in self.links.values_mut() {
                            if other.master.as_deref() == Some(*name) {
                                other.master = None;
                            }
                        }
                    }
                    LinkKind::Other => {}
                }
                ok("")
            }
            ["addr", "add", cidr, "dev", name] => match self.links.get_mut(*name) {
                Some(link) => {
                    link.addrs.push(cidr.to_string());
                    ok("")
                }
                None => missing(name),
            },
            ["link", "set", name, "up"] => match self.links.get_mut(*name) {
                Some(link) => {
                    link.up = true;
                    ok("")
                }
                None => missing(name),
            },
            ["link", "set", name, "master", bridge] => {
                if !matches!(
                    self.links.get(*bridge).map(|l| &l.kind),
                    Some(LinkKind::Bridge)
                ) {
                    return missing(bridge);
                }
                match self.links.get_mut(*name) {
                    Some(link) => {
                        link.master = Some(bridge.to_string());
                        ok("")
                    }
                    None => missing(name),
                }
            }
            ["link", "set", name, "netns", _pid] => {
                // The peer moves into the container namespace and leaves the host.
                let Some(link) = self.links.remove(*name) else {
                    return missing(name);
                };
                if let LinkKind::Veth { peer } = &link.kind
                    && let Some(host_side) = self.links.get_mut(peer)
                {
                    host_side.kind = LinkKind::Veth {
                        peer: String::new(),
                    };
                }
                ok("")
            }
            _ => fail(format!("unsupported fake ip command: {args:?}")),
        }
    }

    fn iptables(&mut self, args: &[&str]) -> io::Result<CmdOutput> {
        let mut rest = args;
        let mut table = "filter";
        if let ["-t", name, tail @ ..] = rest {
            table = name;
            rest = tail;
        }
        let [op, chain, tail @ ..] = rest else {
            return fail("bad iptables invocation");
        };
        let mut spec = tail;
        let mut position = None;
        if *op == "-I"
            && let [first, tail @ ..] = spec
            && let Ok(index) = first.parse::<usize>()
        {
            position = Some(index);
            spec = tail;
        }
        if self.comment_match_missing && spec.contains(&"comment") {
            return fail("iptables v1.8.10 (legacy): Couldn't load match `comment'\n");
        }
        let spec: Vec<String> = spec.iter().map(|s| s.to_string()).collect();
        let rules = self.chain(table, chain);
        let found = rules.iter().position(|rule| *rule == spec);
        match *op {
            "-C" => match found {
                Some(_) => ok(""),
                None => fail("iptables: Bad rule (does a matching rule exist in that chain?).\n"),
            },
            "-A" => {
                rules.push(spec);
                ok("")
            }
            "-I" => {
                let index = position.unwrap_or(1).saturating_sub(1).min(rules.len());
                rules.insert(index, spec);
                ok("")
            }
            "-D" => match found {
                Some(index) => {
                    rules.remove(index);
                    ok("")
                }
                None => fail("iptables: Bad rule (does a matching rule exist in that chain?).\n"),
            },
            _ => fail("unsupported iptables operation"),
        }
    }
}

impl NetHost for FakeHost {
    fn run(&mut self, program: &str, args: &[&str]) -> io::Result<CmdOutput> {
        let line = format!("{program} {}", args.join(" "));
        self.log.push(line.clone());
        if self.missing_programs.iter().any(|p| p == program) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no such program"));
        }
        if self.failures.iter().any(|prefix| line.starts_with(prefix)) {
            return fail("injected failure\n");
        }
        if let Some((_, stdout)) = self
            .output_overrides
            .iter()
            .find(|(prefix, _)| line.starts_with(prefix.as_str()))
        {
            return ok(stdout.clone());
        }
        match program {
            "ip" => self.ip(args),
            "iptables" => self.iptables(args),
            "nsenter" => ok(""),
            _ => fail(format!("unsupported fake program {program}")),
        }
    }

    fn start_daemon(&mut self, program: &str, args: &[&str]) -> io::Result<bool> {
        let line = format!("{program} {}", args.join(" "));
        self.log.push(line.clone());
        if self.missing_programs.iter().any(|p| p == program) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no such program"));
        }
        if self.failures.iter().any(|prefix| line.starts_with(prefix)) {
            return Ok(false);
        }
        let mut cmdline = vec![program];
        cmdline.extend_from_slice(args);
        let pid = self.spawn_process(&cmdline);
        self.files
            .insert(super::DNSMASQ_PID_FILE.into(), format!("{pid}\n"));
        Ok(true)
    }

    fn read_file(&mut self, path: &str) -> io::Result<String> {
        let not_found = || io::Error::new(io::ErrorKind::NotFound, path.to_string());
        if let Some(pid) = path
            .strip_prefix("/proc/")
            .and_then(|rest| rest.strip_suffix("/cmdline"))
        {
            let pid: u32 = pid.parse().map_err(|_| not_found())?;
            return self.processes.get(&pid).cloned().ok_or_else(not_found);
        }
        self.files.get(path).cloned().ok_or_else(not_found)
    }

    fn write_file(&mut self, path: &str, contents: &str) -> io::Result<()> {
        let line = format!("write {path} {contents}");
        self.log.push(line.clone());
        if self.failures.iter().any(|prefix| line.starts_with(prefix)) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "injected failure",
            ));
        }
        self.files.insert(path.to_string(), contents.to_string());
        Ok(())
    }

    fn terminate_verified(
        &mut self,
        pid: u32,
        expected: &dyn Fn(&str) -> bool,
    ) -> io::Result<bool> {
        self.log.push(format!("terminate {pid}"));
        match self.processes.get(&pid) {
            Some(cmdline) if expected(cmdline) => {
                self.processes.remove(&pid);
                self.terminated.push(pid);
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}
