use ls_testkit::{MemBackend, conformance, vp};

#[tokio::test]
async fn posix_like() {
    conformance::run_all(&MemBackend::posix("p"), &vp("base")).await.unwrap();
}
#[tokio::test]
async fn object_store_like() {
    conformance::run_all(&MemBackend::object_store("o"), &vp("base")).await.unwrap();
}
#[tokio::test]
async fn storj_like() {
    conformance::run_all(&MemBackend::storj_like("s"), &vp("base")).await.unwrap();
}
#[tokio::test]
async fn ftp_like() {
    conformance::run_all(&MemBackend::ftp_like("f"), &vp("base")).await.unwrap();
}
