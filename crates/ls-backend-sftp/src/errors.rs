//! Mapping of SSH / SFTP failures to [`ls_vfs::ErrorKind`].

use ls_vfs::{Error, ErrorKind};
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::protocol::StatusCode;

/// Does this SFTP client error mean the connection itself is unusable?
pub(crate) fn is_connection_error(e: &SftpError) -> bool {
    match e {
        SftpError::IO(_) | SftpError::Timeout | SftpError::UnexpectedBehavior(_) => true,
        SftpError::Status(s) => matches!(s.status_code, StatusCode::NoConnection | StatusCode::ConnectionLost),
        SftpError::Limited(_) | SftpError::UnexpectedPacket => false,
    }
}

pub(crate) fn is_status(e: &SftpError, code: StatusCode) -> bool {
    matches!(e, SftpError::Status(s) if s.status_code == code)
}

/// `what` names the operation and path for the message, e.g. `stat a/b`.
pub(crate) fn map_sftp(e: SftpError, what: &str) -> Error {
    match e {
        SftpError::Status(s) => {
            let kind = match s.status_code {
                StatusCode::NoSuchFile => ErrorKind::NotFound,
                StatusCode::PermissionDenied => ErrorKind::PermissionDenied,
                StatusCode::OpUnsupported => ErrorKind::Unsupported,
                StatusCode::NoConnection | StatusCode::ConnectionLost => ErrorKind::Transient,
                StatusCode::Failure => kind_from_text(&s.error_message),
                StatusCode::Ok | StatusCode::Eof | StatusCode::BadMessage => ErrorKind::Other,
            };
            let msg = if s.error_message.is_empty() { s.status_code.to_string() } else { s.error_message };
            Error::new(kind, format!("{what}: {msg}"))
        }
        SftpError::Timeout => Error::new(ErrorKind::Transient, format!("{what}: the server did not answer in time")),
        SftpError::IO(m) => Error::new(ErrorKind::Transient, format!("{what}: connection lost ({m})")),
        SftpError::UnexpectedBehavior(m) => Error::new(ErrorKind::Transient, format!("{what}: connection lost ({m})")),
        SftpError::Limited(m) => Error::new(ErrorKind::Other, format!("{what}: {m}")),
        SftpError::UnexpectedPacket => {
            Error::new(ErrorKind::Other, format!("{what}: unexpected reply from the server"))
        }
    }
}

/// SFTP v3 has only a generic failure code; servers put the reason in the text.
fn kind_from_text(msg: &str) -> ErrorKind {
    let m = msg.to_ascii_lowercase();
    if m.contains("no space") || m.contains("quota") || m.contains("disk full") {
        ErrorKind::NoSpace
    } else if m.contains("already exists") || m.contains("file exists") {
        ErrorKind::AlreadyExists
    } else if m.contains("permission denied") || m.contains("access denied") || m.contains("read-only") {
        ErrorKind::PermissionDenied
    } else {
        ErrorKind::Other
    }
}

pub(crate) fn map_ssh(e: russh::Error, what: &str) -> Error {
    use russh::Error as E;
    let kind = match &e {
        E::IO(io) => Error::from(std::io::Error::from(io.kind())).kind,
        E::HUP | E::Disconnect | E::ConnectionTimeout | E::KeepaliveTimeout | E::InactivityTimeout | E::SendError => {
            ErrorKind::Transient
        }
        E::UnknownKey | E::KeyChanged { .. } | E::WrongServerSig => ErrorKind::Untrusted,
        E::NotAuthenticated | E::NoAuthMethod | E::UnsupportedAuthMethod => ErrorKind::Auth,
        _ => ErrorKind::Other,
    };
    // An I/O error whose kind we cannot classify during an SSH exchange is
    // almost always the peer going away.
    let kind = if matches!(e, E::IO(_)) && kind == ErrorKind::Other { ErrorKind::Transient } else { kind };
    Error::new(kind, format!("{what}: {e}"))
}
