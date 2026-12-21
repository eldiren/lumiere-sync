//! The shared backend conformance suite against an in-process S3 server.

mod common;

use common::TestServer;
use ls_backend_s3::S3Backend;
use ls_testkit::{conformance, vp};
use ls_vfs::{Backend, VPath};

async fn run(server: &TestServer, b: &S3Backend, base: &VPath, bucket: &str) {
    conformance::run_all(b, base).await.unwrap();
    // The suite cleans up after itself; nothing may be left on the server.
    assert_eq!(server.s3.keys(bucket), Vec::<String>::new());
    assert_eq!(server.s3.pending_uploads(bucket), 0, "multipart uploads were left behind");
    // The large object really went through the multipart path.
    assert!(server.s3.calls("CompleteMultipartUpload") >= 2);
    assert!(server.s3.calls("ListParts") >= 1);
}

#[tokio::test]
async fn fixed_bucket() {
    let server = TestServer::start(&["conf"]).await;
    let b = server.backend(Some("conf")).await;
    assert_eq!(b.display_name(), "s3://conf");
    run(&server, &b, &VPath::root(), "conf").await;
}

#[tokio::test]
async fn fixed_bucket_base_folder() {
    let server = TestServer::start(&["conf"]).await;
    let b = server.backend(Some("conf")).await;
    run(&server, &b, &vp("base/folder"), "conf").await;
}

#[tokio::test]
async fn fixed_bucket_with_configured_prefix() {
    let server = TestServer::start(&["conf"]).await;
    let mut cfg = server.config(Some("conf"));
    cfg.prefix = "team/data".into();
    let b = S3Backend::connect(cfg).await.unwrap().with_part_limits(common::MIN_PART, 1 << 20, 10_000);
    run(&server, &b, &VPath::root(), "conf").await;
}

#[tokio::test]
async fn no_bucket_base_folder_inside_a_bucket() {
    let server = TestServer::start(&["conf", "other"]).await;
    let b = server.backend(None).await;
    assert_eq!(b.display_name(), server.addr.to_string());
    run(&server, &b, &vp("conf/base"), "conf").await;
}

#[tokio::test]
async fn without_conditional_writes() {
    // A provider that ignores `If-None-Match`: the backend must HEAD instead (REN-6).
    let server = TestServer::start(&["conf"]).await;
    server.s3.state().conditional_put = false;
    let b = server.backend(Some("conf")).await.with_conditional_put(false);
    run(&server, &b, &vp("base"), "conf").await;
}
