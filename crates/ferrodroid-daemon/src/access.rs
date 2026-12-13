//! Decides which local user may control the daemon and checks connecting peers.
//!
//! Access is limited to root plus exactly one desktop user (the *client UID*). The client UID
//! comes from a trusted source only:
//!
//! 1. `--allow-user` given by root, e.g. in the root-owned systemd unit.
//! 2. `PKEXEC_UID`, which pkexec sets after it has cleared the caller's environment.
//! 3. `SUDO_UID`, which sudo sets for the invoking user.
//! 4. Otherwise the daemon's own effective UID (root-only access when running as root).
//!
//! An unprivileged daemon ignores all of these and only serves its own UID.
//!
//! The kernel's overflow UID (normally 65534, `nobody`) is never accepted as the client UID:
//! peer credentials report every user that is unmapped in the daemon's user namespace, such
//! as a container's users, as that UID.

use anyhow::{Context, Result, bail};
use std::ffi::OsStr;
use std::fmt;

/// Where the client UID came from. Logged at startup so operators can see who controls the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessSource {
    /// `--allow-user` supplied by root.
    Explicit,
    /// `PKEXEC_UID` set by pkexec.
    Pkexec,
    /// `SUDO_UID` set by sudo.
    Sudo,
    /// The daemon's own effective UID.
    OwnUid,
}

impl fmt::Display for AccessSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            AccessSource::Explicit => "--allow-user",
            AccessSource::Pkexec => "PKEXEC_UID",
            AccessSource::Sudo => "SUDO_UID",
            AccessSource::OwnUid => "daemon UID",
        })
    }
}

/// Root plus one client UID may talk to the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccessPolicy {
    client_uid: u32,
    source: AccessSource,
}

impl AccessPolicy {
    pub fn new(client_uid: u32, source: AccessSource) -> Self {
        Self { client_uid, source }
    }

    /// UID that owns the daemon socket and may send requests besides root.
    pub fn client_uid(&self) -> u32 {
        self.client_uid
    }

    pub fn source(&self) -> AccessSource {
        self.source
    }

    /// Whether a peer with this UID may send requests.
    pub fn permits(&self, peer_uid: u32) -> bool {
        peer_uid == 0 || peer_uid == self.client_uid
    }
}

/// Inputs for [`resolve_policy`]; kept separate from the process environment for testing.
#[derive(Debug, Default, Clone, Copy)]
pub struct AccessInputs<'a> {
    /// Effective UID of the daemon.
    pub euid: u32,
    /// UID from `--allow-user`, already resolved from a user name.
    pub explicit_uid: Option<u32>,
    /// Raw `PKEXEC_UID` value.
    pub pkexec_uid: Option<&'a OsStr>,
    /// Raw `SUDO_UID` value.
    pub sudo_uid: Option<&'a OsStr>,
}

/// Kernel default of `/proc/sys/kernel/overflowuid`.
const DEFAULT_OVERFLOW_UID: u32 = 65534;
const OVERFLOW_UID_PATH: &str = "/proc/sys/kernel/overflowuid";

/// The UID the kernel reports for unmapped users; the default when it cannot be read.
fn overflow_uid() -> u32 {
    std::fs::read_to_string(OVERFLOW_UID_PATH)
        .ok()
        .and_then(|raw| raw.trim().parse().ok())
        .unwrap_or(DEFAULT_OVERFLOW_UID)
}

/// Determines the client UID from trusted sources only. See the module docs for the order.
pub fn resolve_policy(inputs: AccessInputs<'_>) -> Result<AccessPolicy> {
    resolve_policy_with(inputs, overflow_uid())
}

fn resolve_policy_with(inputs: AccessInputs<'_>, overflow: u32) -> Result<AccessPolicy> {
    let policy = select_client(inputs)?;
    let uid = policy.client_uid();
    if uid != 0 && (uid == overflow || uid == DEFAULT_OVERFLOW_UID) {
        bail!(
            "UID {uid} ({}) cannot control ferrodroidd: the kernel reports users of other user \
             namespaces, such as containers, as this UID. Grant access to the desktop user's \
             own UID instead, for example with --allow-user",
            policy.source()
        );
    }
    Ok(policy)
}

fn select_client(inputs: AccessInputs<'_>) -> Result<AccessPolicy> {
    if inputs.euid != 0 {
        if let Some(uid) = inputs.explicit_uid
            && uid != inputs.euid
        {
            bail!(
                "--allow-user {uid} needs root; an unprivileged ferrodroidd only serves its own UID {}",
                inputs.euid
            );
        }
        return Ok(AccessPolicy::new(inputs.euid, AccessSource::OwnUid));
    }

    let delegated = match (inputs.pkexec_uid, inputs.sudo_uid) {
        (Some(raw), _) => Some((parse_uid(raw, "PKEXEC_UID")?, AccessSource::Pkexec)),
        (None, Some(raw)) => Some((parse_uid(raw, "SUDO_UID")?, AccessSource::Sudo)),
        (None, None) => None,
    };

    match (inputs.explicit_uid, delegated) {
        (Some(explicit), Some((caller, source))) if caller != 0 && caller != explicit => bail!(
            "--allow-user {explicit} does not match the invoking user {caller} ({source}); \
             start ferrodroidd from a root shell or service to grant another user access"
        ),
        (Some(explicit), _) => Ok(AccessPolicy::new(explicit, AccessSource::Explicit)),
        (None, Some((caller, source))) => Ok(AccessPolicy::new(caller, source)),
        (None, None) => Ok(AccessPolicy::new(0, AccessSource::OwnUid)),
    }
}

/// Parses a numeric UID from an environment variable set by pkexec or sudo.
fn parse_uid(raw: &OsStr, name: &str) -> Result<u32> {
    let text = raw
        .to_str()
        .with_context(|| format!("{name} is not valid UTF-8"))?;
    if text.is_empty() || text.len() > 10 || !text.bytes().all(|b| b.is_ascii_digit()) {
        bail!("{name} must be a decimal UID, got {text:?}");
    }
    let uid: u32 = text
        .parse()
        .with_context(|| format!("{name} is out of range: {text:?}"))?;
    if uid == u32::MAX {
        bail!("{name} must not be the invalid UID {uid}");
    }
    Ok(uid)
}

/// Resolves a `--allow-user` value: a decimal UID or a user name from the system database.
pub fn resolve_user_arg(value: &str) -> Result<u32> {
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        return parse_uid(OsStr::new(value), "--allow-user");
    }
    if !is_plausible_user_name(value) {
        bail!("--allow-user {value:?} is neither a UID nor a valid user name");
    }
    match nix::unistd::User::from_name(value) {
        Ok(Some(user)) => Ok(user.uid.as_raw()),
        Ok(None) => bail!("--allow-user: unknown user {value:?}"),
        Err(err) => bail!("--allow-user: could not look up user {value:?}: {err}"),
    }
}

fn is_plausible_user_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'$'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs(euid: u32) -> AccessInputs<'static> {
        AccessInputs {
            euid,
            ..AccessInputs::default()
        }
    }

    #[test]
    fn unprivileged_daemon_serves_only_its_own_uid() {
        let policy = resolve_policy(AccessInputs {
            pkexec_uid: Some(OsStr::new("1001")),
            sudo_uid: Some(OsStr::new("1002")),
            ..inputs(1000)
        })
        .unwrap();
        assert_eq!(policy.client_uid(), 1000);
        assert_eq!(policy.source(), AccessSource::OwnUid);
        assert!(policy.permits(1000));
        assert!(policy.permits(0));
        assert!(!policy.permits(1001));
    }

    #[test]
    fn unprivileged_daemon_rejects_foreign_allow_user() {
        let err = resolve_policy(AccessInputs {
            explicit_uid: Some(1001),
            ..inputs(1000)
        })
        .unwrap_err();
        assert!(err.to_string().contains("needs root"));
        assert!(
            resolve_policy(AccessInputs {
                explicit_uid: Some(1000),
                ..inputs(1000)
            })
            .is_ok()
        );
    }

    #[test]
    fn root_prefers_pkexec_then_sudo() {
        let policy = resolve_policy(AccessInputs {
            pkexec_uid: Some(OsStr::new("1000")),
            sudo_uid: Some(OsStr::new("1005")),
            ..inputs(0)
        })
        .unwrap();
        assert_eq!(policy, AccessPolicy::new(1000, AccessSource::Pkexec));

        let policy = resolve_policy(AccessInputs {
            sudo_uid: Some(OsStr::new("1005")),
            ..inputs(0)
        })
        .unwrap();
        assert_eq!(policy, AccessPolicy::new(1005, AccessSource::Sudo));
        assert!(policy.permits(1005));
        assert!(!policy.permits(1000));
    }

    #[test]
    fn root_without_context_is_root_only() {
        let policy = resolve_policy(inputs(0)).unwrap();
        assert_eq!(policy, AccessPolicy::new(0, AccessSource::OwnUid));
        assert!(policy.permits(0));
        assert!(!policy.permits(1000));
    }

    #[test]
    fn explicit_user_must_match_delegating_caller() {
        let policy = resolve_policy(AccessInputs {
            explicit_uid: Some(1000),
            ..inputs(0)
        })
        .unwrap();
        assert_eq!(policy, AccessPolicy::new(1000, AccessSource::Explicit));

        let policy = resolve_policy(AccessInputs {
            explicit_uid: Some(1000),
            pkexec_uid: Some(OsStr::new("1000")),
            ..inputs(0)
        })
        .unwrap();
        assert_eq!(policy.client_uid(), 1000);

        // A root shell entered via sudo may name any user.
        let policy = resolve_policy(AccessInputs {
            explicit_uid: Some(1000),
            sudo_uid: Some(OsStr::new("0")),
            ..inputs(0)
        })
        .unwrap();
        assert_eq!(policy.client_uid(), 1000);

        let err = resolve_policy(AccessInputs {
            explicit_uid: Some(1001),
            pkexec_uid: Some(OsStr::new("1000")),
            ..inputs(0)
        })
        .unwrap_err();
        assert!(err.to_string().contains("does not match"));
    }

    #[test]
    fn malformed_delegation_uids_are_rejected() {
        for raw in ["", "abc", "-1", "1000 ", "+5", "99999999999", "4294967295"] {
            let result = resolve_policy(AccessInputs {
                pkexec_uid: Some(OsStr::new(raw)),
                ..inputs(0)
            });
            assert!(result.is_err(), "PKEXEC_UID {raw:?} should be rejected");
            let result = resolve_policy(AccessInputs {
                sudo_uid: Some(OsStr::new(raw)),
                ..inputs(0)
            });
            assert!(result.is_err(), "SUDO_UID {raw:?} should be rejected");
        }
    }

    #[test]
    fn overflow_uid_is_never_a_desktop_identity() {
        let pkexec = OsStr::new("65534");
        let denied = [
            AccessInputs {
                explicit_uid: Some(65534),
                ..inputs(0)
            },
            AccessInputs {
                pkexec_uid: Some(pkexec),
                ..inputs(0)
            },
            AccessInputs {
                sudo_uid: Some(pkexec),
                ..inputs(0)
            },
            inputs(65534),
        ];
        for case in denied {
            let err = resolve_policy_with(case, 65534).unwrap_err();
            assert!(err.to_string().contains("user namespaces"), "{err}");
        }

        // A changed overflow UID is honoured, and the default stays reserved.
        let custom = AccessInputs {
            explicit_uid: Some(70000),
            ..inputs(0)
        };
        assert!(resolve_policy_with(custom, 70000).is_err());
        let default = AccessInputs {
            explicit_uid: Some(65534),
            ..inputs(0)
        };
        assert!(resolve_policy_with(default, 70000).is_err());

        // Ordinary desktop users and root-only access stay allowed.
        let policy = resolve_policy_with(
            AccessInputs {
                explicit_uid: Some(1000),
                ..inputs(0)
            },
            65534,
        )
        .unwrap();
        assert!(policy.permits(1000));
        assert!(!policy.permits(65534));
        assert!(!policy.permits(1001));
        assert_eq!(resolve_policy_with(inputs(0), 0).unwrap().client_uid(), 0);
    }

    #[test]
    fn allow_user_argument_parsing() {
        assert_eq!(resolve_user_arg("1000").unwrap(), 1000);
        assert_eq!(resolve_user_arg("root").unwrap(), 0);
        assert!(resolve_user_arg("").is_err());
        assert!(resolve_user_arg("-x").is_err());
        assert!(resolve_user_arg("bad/name").is_err());
        assert!(resolve_user_arg("4294967295").is_err());
    }
}
