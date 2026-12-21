use std::sync::Arc;
use std::time::Duration;

use russh::client;
use russh::keys::agent::client::AgentClient;
use russh::keys::{HashAlg, PrivateKey, PrivateKeyWithHashAlg};

use crate::{
    SshAsyncSession, SshCredentials, SshHostKeyCheck, SshSessionError, SshSessionWrapper,
};

/// The client side of a session: it checks the key the server shows as `host_key_check` says.
pub struct MySshClientHandler {
    host: String,
    port: u16,
    host_key_check: SshHostKeyCheck,
}

impl MySshClientHandler {
    pub fn new(host: String, port: u16, host_key_check: SshHostKeyCheck) -> Self {
        Self {
            host,
            port,
            host_key_check,
        }
    }
}

impl client::Handler for MySshClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        self.host_key_check
            .check(&self.host, self.port, server_public_key)
    }
}

pub struct SshSessionSingleThreaded {
    pub ssh_session: Option<Arc<SshSessionWrapper>>,
    pub home_variable: Option<String>,
}

impl SshSessionSingleThreaded {
    pub fn new() -> Self {
        Self {
            ssh_session: None,
            home_variable: None,
        }
    }

    pub async fn get(
        &mut self,
        credentials: &Arc<SshCredentials>,
    ) -> Result<Arc<SshSessionWrapper>, SshSessionError> {
        self.get_with_host_key_check(credentials, &SshHostKeyCheck::AcceptAny)
            .await
    }

    /// The session, opened when there is none yet, with the server's key checked as
    /// `host_key_check` says.
    pub async fn get_with_host_key_check(
        &mut self,
        credentials: &Arc<SshCredentials>,
        host_key_check: &SshHostKeyCheck,
    ) -> Result<Arc<SshSessionWrapper>, SshSessionError> {
        if self.ssh_session.is_none() {
            let creds = credentials.clone();
            let host_key_check = host_key_check.clone();
            // Run the russh init in its own task to avoid leaking russh's
            // internal HRTB future state into the calling spawned future.
            let session = tokio::spawn(init_ssh_session_with_host_key_check(
                creds,
                host_key_check,
            ))
                .await
                .map_err(|e| SshSessionError::Other(format!("join error: {:?}", e)))??;
            self.ssh_session = Some(SshSessionWrapper::new(session).into());
        }

        Ok(self.ssh_session.as_ref().unwrap().clone())
    }

    pub async fn disconnect(&mut self, description: String) {
        if let Some(session) = self.ssh_session.take() {
            // Run russh's disconnect in its own task so its future state
            // (which holds russh-internal references) does not propagate
            // into the caller's spawned future.
            let _ = tokio::spawn(async move {
                session.disconnect(description).await;
            })
            .await;
        }
    }
}

pub async fn init_ssh_session(
    ssh_credentials: &Arc<SshCredentials>,
) -> Result<SshAsyncSession, SshSessionError> {
    init_ssh_session_owned(ssh_credentials.clone()).await
}

pub async fn init_ssh_session_owned(
    ssh_credentials: Arc<SshCredentials>,
) -> Result<SshAsyncSession, SshSessionError> {
    init_ssh_session_with_host_key_check(ssh_credentials, SshHostKeyCheck::AcceptAny).await
}

/// A session opened with `ssh_credentials`, the server's key checked as `host_key_check` says.
pub async fn init_ssh_session_with_host_key_check(
    ssh_credentials: Arc<SshCredentials>,
    host_key_check: SshHostKeyCheck,
) -> Result<SshAsyncSession, SshSessionError> {
    let mut config = client::Config::default();
    config.keepalive_interval = Some(Duration::from_secs(30));
    config.keepalive_max = 3;
    let config = Arc::new(config);

    // Convert all credential fields into owned values up-front so that no
    // `&String` (or other borrowed) references from the `match` destructure
    // are kept alive across any russh await — borrows of locals would
    // otherwise propagate HRTB lifetimes that confuse Send auto-derivation.
    let prepared = match ssh_credentials.as_ref() {
        SshCredentials::SshAgent {
            ssh_remote_host,
            ssh_remote_port,
            ssh_user_name,
        } => PreparedAuth::Agent {
            addr: (ssh_remote_host.clone(), *ssh_remote_port),
            user_name: ssh_user_name.clone(),
        },
        SshCredentials::UserNameAndPassword {
            ssh_remote_host,
            ssh_remote_port,
            ssh_user_name,
            password,
        } => PreparedAuth::Password {
            addr: (ssh_remote_host.clone(), *ssh_remote_port),
            user_name: ssh_user_name.clone(),
            password: password.clone(),
        },
        SshCredentials::PrivateKey {
            ssh_remote_host,
            ssh_remote_port,
            ssh_user_name,
            private_key,
            passphrase,
        } => PreparedAuth::PrivateKey {
            addr: (ssh_remote_host.clone(), *ssh_remote_port),
            user_name: ssh_user_name.clone(),
            private_key: private_key.clone(),
            passphrase: passphrase.clone(),
        },
    };

    let handler = |(host, port): &(String, u16)| {
        MySshClientHandler::new(host.clone(), *port, host_key_check.clone())
    };

    match prepared {
        PreparedAuth::Agent { addr, user_name } => {
            let handler = handler(&addr);
            ssh_agent_authenticate(config, addr, user_name, handler).await
        }
        PreparedAuth::Password {
            addr,
            user_name,
            password,
        } => {
            let handler = handler(&addr);
            password_authenticate(config, addr, user_name, password, handler).await
        }
        PreparedAuth::PrivateKey {
            addr,
            user_name,
            private_key,
            passphrase,
        } => {
            let handler = handler(&addr);
            private_key_authenticate(config, addr, user_name, private_key, passphrase, handler)
                .await
        }
    }
}

enum PreparedAuth {
    Agent {
        addr: (String, u16),
        user_name: String,
    },
    Password {
        addr: (String, u16),
        user_name: String,
        password: String,
    },
    PrivateKey {
        addr: (String, u16),
        user_name: String,
        private_key: String,
        passphrase: Option<String>,
    },
}

async fn password_authenticate(
    config: Arc<client::Config>,
    addr: (String, u16),
    user_name: String,
    password: String,
    handler: MySshClientHandler,
) -> Result<SshAsyncSession, SshSessionError> {
    let mut session = client::connect(config, addr, handler).await?;
    let auth_res = session.authenticate_password(user_name, password).await?;
    if !auth_res.success() {
        return Err(SshSessionError::SshAuthenticationError);
    }
    Ok(session)
}

async fn private_key_authenticate(
    config: Arc<client::Config>,
    addr: (String, u16),
    user_name: String,
    private_key: String,
    passphrase: Option<String>,
    handler: MySshClientHandler,
) -> Result<SshAsyncSession, SshSessionError> {
    let mut session = client::connect(config, addr, handler).await?;

    let key =
        PrivateKey::from_openssh(private_key.as_bytes()).map_err(russh::keys::Error::from)?;

    let key = if let Some(ref passphrase) = passphrase {
        if key.is_encrypted() {
            key.decrypt(passphrase).map_err(russh::keys::Error::from)?
        } else {
            key
        }
    } else {
        key
    };

    let hash_alg: Option<HashAlg> = session.best_supported_rsa_hash().await?.flatten();
    let key_with_alg = PrivateKeyWithHashAlg::new(Arc::new(key), hash_alg);

    let auth_res = session
        .authenticate_publickey(user_name, key_with_alg)
        .await?;

    if !auth_res.success() {
        return Err(SshSessionError::SshAuthenticationError);
    }

    Ok(session)
}

async fn ssh_agent_authenticate(
    config: Arc<client::Config>,
    addr: (String, u16),
    user_name: String,
    handler: MySshClientHandler,
) -> Result<SshAsyncSession, SshSessionError> {
    let mut session = client::connect(config, addr, handler).await?;

    #[cfg(unix)]
    let mut agent = AgentClient::connect_env()
        .await
        .map_err(SshSessionError::SshKeysError)?;

    // The agent of OpenSSH for Windows listens on a named pipe; SSH_AUTH_SOCK, when set, names
    // another one.
    #[cfg(windows)]
    let mut agent = AgentClient::connect_named_pipe(
        std::env::var("SSH_AUTH_SOCK")
            .unwrap_or_else(|_| r"\\.\pipe\openssh-ssh-agent".to_string()),
    )
    .await
    .map_err(SshSessionError::SshKeysError)?;
    let identities = agent
        .request_identities()
        .await
        .map_err(SshSessionError::SshKeysError)?;

    if identities.is_empty() {
        return Err(SshSessionError::Other(
            "ssh-agent has no identities".to_string(),
        ));
    }

    let hash_alg = session.best_supported_rsa_hash().await?.flatten();
    let mut authenticated = false;
    for identity in identities {
        let public_key = identity.public_key().into_owned();
        let auth_res = session
            .authenticate_publickey_with(user_name.clone(), public_key, hash_alg, &mut agent)
            .await
            .map_err(|e| SshSessionError::Other(format!("agent auth error: {:?}", e)))?;

        if auth_res.success() {
            authenticated = true;
            break;
        }
    }

    if !authenticated {
        return Err(SshSessionError::SshAuthenticationError);
    }

    Ok(session)
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use tokio::net::TcpListener;

    use crate::SshCredentials;

    use super::init_ssh_session;

    // The ssh host is a name, not an ip. Behind it stands a listener which is not
    // an ssh server: it takes the connection and closes it. So the session fails
    // to open, and the connection the listener got shows the name was resolved.
    async fn open_session_by_host_name(
        credentials: impl FnOnce(String, u16) -> SshCredentials,
    ) -> (bool, bool) {
        let listener = TcpListener::bind("localhost:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let connected = tokio::spawn(async move { listener.accept().await.is_ok() });

        let credentials = Arc::new(credentials("localhost".to_string(), port));
        let result = tokio::time::timeout(Duration::from_secs(10), init_ssh_session(&credentials))
            .await
            .expect("opening the session must not hang");

        let connected = tokio::time::timeout(Duration::from_secs(10), connected)
            .await
            .expect("nothing has connected to the listener")
            .unwrap();

        (result.is_err(), connected)
    }

    #[tokio::test]
    async fn test_host_name_with_ssh_agent() {
        let (is_err, connected) = open_session_by_host_name(|host, port| SshCredentials::SshAgent {
            ssh_remote_host: host,
            ssh_remote_port: port,
            ssh_user_name: "user".to_string(),
        })
        .await;

        assert!(connected);
        assert!(is_err);
    }

    #[tokio::test]
    async fn test_host_name_with_password() {
        let (is_err, connected) =
            open_session_by_host_name(|host, port| SshCredentials::UserNameAndPassword {
                ssh_remote_host: host,
                ssh_remote_port: port,
                ssh_user_name: "user".to_string(),
                password: "password".to_string(),
            })
            .await;

        assert!(connected);
        assert!(is_err);
    }

    #[tokio::test]
    async fn test_host_name_with_private_key() {
        let (is_err, connected) =
            open_session_by_host_name(|host, port| SshCredentials::PrivateKey {
                ssh_remote_host: host,
                ssh_remote_port: port,
                ssh_user_name: "user".to_string(),
                private_key: "not a key".to_string(),
                passphrase: None,
            })
            .await;

        assert!(connected);
        assert!(is_err);
    }
}
