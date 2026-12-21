//! Strategy selection for rename/move (spec §6.1). Pure functions: the
//! journaled execution lives in `ls-engine`.

use crate::{Capabilities, RenameSupport};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MoveMethod {
    /// One native call moves the file or the whole folder.
    NativeRename,
    /// One server-side move per object under the prefix; no data moves.
    PerObjectMove,
    /// Server-side copy, verify, delete source. No data passes through the client.
    ServerCopyDelete,
    /// Download + upload, verify, delete source.
    TransferDelete,
}

impl MoveMethod {
    /// Does the client carry the bytes?
    pub fn transfers_data(self) -> bool {
        matches!(self, MoveMethod::TransferDelete)
    }
    /// Is the operation a multi-step emulation that must be journaled (REN-2)?
    pub fn is_emulated(self, is_dir: bool) -> bool {
        match self {
            MoveMethod::NativeRename => false,
            MoveMethod::PerObjectMove => is_dir,
            _ => true,
        }
    }
    pub fn describe(self) -> &'static str {
        match self {
            MoveMethod::NativeRename => "native rename",
            MoveMethod::PerObjectMove => "server-side move per object",
            MoveMethod::ServerCopyDelete => "server-side copy, verify, delete",
            MoveMethod::TransferDelete => "transfer, verify, delete",
        }
    }
}

/// Pick how to move `src` to `dst`.
pub fn plan_move(src: &Capabilities, dst: &Capabilities, same_endpoint: bool, is_dir: bool) -> MoveMethod {
    if same_endpoint {
        match src.rename {
            RenameSupport::Atomic => return MoveMethod::NativeRename,
            RenameSupport::PerObject => {
                return if is_dir { MoveMethod::PerObjectMove } else { MoveMethod::NativeRename };
            }
            RenameSupport::None => {}
        }
        if src.server_copy.is_some() {
            return MoveMethod::ServerCopyDelete;
        }
    }
    let _ = dst;
    MoveMethod::TransferDelete
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Capabilities, CopyLimits};

    #[test]
    fn strategies() {
        let mut posix = Capabilities::minimal();
        posix.rename = RenameSupport::Atomic;
        let mut storj = Capabilities::minimal();
        storj.rename = RenameSupport::PerObject;
        storj.server_copy = Some(CopyLimits { max_single: None, multipart_copy: false });
        let mut s3 = Capabilities::minimal();
        s3.server_copy = Some(CopyLimits { max_single: Some(5 << 30), multipart_copy: true });

        assert_eq!(plan_move(&posix, &posix, true, true), MoveMethod::NativeRename);
        assert_eq!(plan_move(&storj, &storj, true, false), MoveMethod::NativeRename);
        assert_eq!(plan_move(&storj, &storj, true, true), MoveMethod::PerObjectMove);
        assert_eq!(plan_move(&s3, &s3, true, false), MoveMethod::ServerCopyDelete);
        assert_eq!(plan_move(&s3, &posix, false, false), MoveMethod::TransferDelete);
        assert_eq!(plan_move(&posix, &posix, false, false), MoveMethod::TransferDelete);
        assert!(MoveMethod::PerObjectMove.is_emulated(true));
        assert!(!MoveMethod::PerObjectMove.is_emulated(false));
    }
}
