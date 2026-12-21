use std::path::PathBuf;

use russh::keys::{PublicKey, PublicKeyOrCertificate};

/// How a session checks the key its server shows when it connects.
///
/// A session made with [`crate::SshSession::new`] takes any key, as sessions always did. One
/// that sends what the server must not see when it is someone else (keys, passwords, data) is
/// made with [`crate::SshSession::new_with_host_key_check`] and a known_hosts check.
#[derive(Debug, Clone, Default)]
pub enum SshHostKeyCheck {
    /// Any key is taken, unchecked: whoever stands between the client and the server can be
    /// the server.
    #[default]
    AcceptAny,
    /// The key has to be the one `~/.ssh/known_hosts` has for the host (with its port, when it
    /// is not 22), as OpenSSH's `StrictHostKeyChecking yes` wants it: a host that is not there,
    /// or is there with another key, is refused.
    KnownHosts,
    /// As [`SshHostKeyCheck::KnownHosts`], with the known_hosts file at this path.
    KnownHostsAt(PathBuf),
}

impl SshHostKeyCheck {
    /// Whether `key`, shown by the server at `host:port`, is the server's: `Ok(false)` for a
    /// host known_hosts does not have, an error for a host it has with another key.
    pub fn check(
        &self,
        host: &str,
        port: u16,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, russh::Error> {
        let certified;
        let key: &PublicKey = match key {
            PublicKeyOrCertificate::PublicKey { key, .. } => key,
            // The host's own key, which the certificate carries: known_hosts has it as a key.
            PublicKeyOrCertificate::Certificate(certificate) => {
                certified = PublicKey::from(certificate.public_key().clone());
                &certified
            }
        };

        let known = match self {
            Self::AcceptAny => return Ok(true),
            Self::KnownHosts => russh::keys::check_known_hosts(host, port, key),
            Self::KnownHostsAt(path) => {
                russh::keys::check_known_hosts_path(host, port, key, path)
            }
        };

        match known {
            Ok(true) => Ok(true),
            Ok(false) => {
                println!(
                    "Ssh host {}:{} is not in known_hosts: not connecting to it",
                    host, port
                );
                Ok(false)
            }
            Err(err) => {
                println!(
                    "Ssh host {}:{} is refused: its key is not the one known_hosts has. Err: {}",
                    host, port, err
                );
                Err(err.into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    /// Two keys made for the tests (their private halves thrown away).
    const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBt55492Ml7pm5TY+tddWhryAPHgIYA+5zloAOQgY40T";
    const OTHER_KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIB4vsc2h1qSJu457yASEiI8OD2FHRYCqGljpVTBtsRcH";

    fn shown(key: &str) -> PublicKeyOrCertificate {
        PublicKeyOrCertificate::PublicKey {
            key: PublicKey::from_openssh(key).unwrap(),
            hash_alg: None,
        }
    }

    fn known_hosts(lines: &str) -> (TempPath, SshHostKeyCheck) {
        let path = TempPath::new();
        std::fs::File::create(&path.0)
            .unwrap()
            .write_all(lines.as_bytes())
            .unwrap();
        let check = SshHostKeyCheck::KnownHostsAt(path.0.clone());
        (path, check)
    }

    #[test]
    fn any_key_is_taken_unchecked() {
        assert!(SshHostKeyCheck::AcceptAny
            .check("server", 22, &shown(KEY))
            .unwrap());
    }

    #[test]
    fn the_known_key_of_a_host_is_taken() {
        let (_file, check) = known_hosts(&format!("server {KEY}\n[server]:2222 {KEY}\n"));
        assert!(check.check("server", 22, &shown(KEY)).unwrap());
        assert!(check.check("server", 2222, &shown(KEY)).unwrap());
    }

    #[test]
    fn a_host_known_hosts_does_not_have_is_refused() {
        let (_file, check) = known_hosts(&format!("server {KEY}\n"));
        assert!(!check.check("other", 22, &shown(KEY)).unwrap());
        assert!(!check.check("server", 2222, &shown(KEY)).unwrap());
        let (_empty, nothing) = known_hosts("");
        assert!(!nothing.check("server", 22, &shown(KEY)).unwrap());
    }

    #[test]
    fn a_host_with_another_key_is_refused() {
        let (_file, check) = known_hosts(&format!("server {KEY}\n"));
        assert!(check.check("server", 22, &shown(OTHER_KEY)).is_err());
    }

    /// A file of a test's own, removed when the test ends.
    struct TempPath(PathBuf);

    impl TempPath {
        fn new() -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            Self(std::env::temp_dir().join(format!(
                "my-ssh-known-hosts-{}-{}",
                std::process::id(),
                n
            )))
        }
    }

    impl Drop for TempPath {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}
