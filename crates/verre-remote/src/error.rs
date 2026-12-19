use thiserror::Error;

pub const PORT_CLOSED_CODE: &str = "SSH_VERRE_PORT_CLOSED";
pub const AUTO_LOGIN_UNAVAILABLE_CODE: &str = "SSH_LOGIN_UNAVAILABLE";
pub const MANUAL_TOKEN_REJECTED_CODE: &str = "SSH_TOKEN_REJECTED";
pub const MANUAL_TOKEN_UNAVAILABLE_CODE: &str = "SSH_TOKEN_UNAVAILABLE";

pub const INSTALL_UNSUPPORTED_CODE: &str = "SSH_INSTALL_UNSUPPORTED";
pub const INSTALL_ALREADY_RUNNING_CODE: &str = "SSH_INSTALL_ALREADY_RUNNING";
pub const INSTALL_USER_SERVICE_CODE: &str = "SSH_INSTALL_USER_SERVICE";
pub const INSTALL_EXISTS_CODE: &str = "SSH_INSTALL_EXISTS";
pub const INSTALL_VERIFY_FAILED_CODE: &str = "SSH_INSTALL_VERIFY_FAILED";
pub const INSTALL_NOT_READY_CODE: &str = "SSH_INSTALL_NOT_READY";
pub const INSTALL_LINGER_CODE: &str = "SSH_INSTALL_LINGER";
pub const INSTALL_BUSY_CODE: &str = "SSH_INSTALL_BUSY";
pub const INSTALL_DOWNGRADE_CODE: &str = "SSH_INSTALL_DOWNGRADE";
pub const INSTALL_FAILED_CODE: &str = "SSH_INSTALL_FAILED";

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RemoteError {
    #[error("Enter an SSH host, user@host, or an alias from your SSH config")]
    InvalidDestination,
    #[error("Enter a Verre port between 1 and 65535")]
    InvalidPort,
    #[error("Install the system OpenSSH client to use SSH hosts")]
    OpenSshMissing,
    #[error("Could not start OpenSSH: {0}")]
    SpawnFailed(String),
    #[error("Could not bind a local SSH tunnel: {0}")]
    LocalBindFailed(String),
    #[error("Timed out reaching the Verre server through SSH")]
    TimedOut,
    #[error("{PORT_CLOSED_CODE}")]
    PortClosed,
    #[error("The remote port did not respond as a Verre server")]
    NotVerreServer,
    #[error("Could not reach Verre through SSH: {0}")]
    SshFailed(String),
    #[error("{AUTO_LOGIN_UNAVAILABLE_CODE}")]
    AutoLoginUnavailable,
    #[error("{MANUAL_TOKEN_REJECTED_CODE}")]
    ManualTokenRejected,
    #[error("{MANUAL_TOKEN_UNAVAILABLE_CODE}")]
    ManualTokenUnavailable,
    #[error("{INSTALL_UNSUPPORTED_CODE}")]
    InstallUnsupported,
    #[error("{INSTALL_ALREADY_RUNNING_CODE}")]
    InstallAlreadyRunning,
    #[error("{INSTALL_USER_SERVICE_CODE}")]
    InstallUserService,
    #[error("{INSTALL_EXISTS_CODE}")]
    InstallExists,
    #[error("{INSTALL_VERIFY_FAILED_CODE}")]
    InstallVerifyFailed,
    #[error("{INSTALL_NOT_READY_CODE}")]
    InstallNotReady,
    #[error("{INSTALL_LINGER_CODE}")]
    InstallLinger,
    #[error("{INSTALL_BUSY_CODE}")]
    InstallBusy,
    #[error("{INSTALL_DOWNGRADE_CODE}")]
    InstallDowngrade,
    #[error("{INSTALL_FAILED_CODE}")]
    InstallFailed,
}

impl RemoteError {
    pub fn into_ui_message(self) -> String {
        self.to_string()
    }
}
