//! Built-in backends. Protocol backends with heavy dependencies live in their
//! own crates (`ls-backend-sftp`, `-ftp`, `-s3`, `-storj`).

#[cfg(feature = "http3")]
pub mod h3;
pub mod hls;
pub mod http;
pub mod local;

pub use http::{HttpBackend, HttpOptions};
pub use local::LocalBackend;
