//! 用真实 HTTP 帧制造响应头已到、正文未读完的断流。每个场景只在隔离子进程放开本机 HTTP。
use super::*;
use crate::store::RemoteCacheGate;
use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyPolicy;
use pretty_assertions::assert_eq;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

const INTERRUPTED: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabc";
const COMPLETE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nbundle";
// 线上 decode 错误也可能由完整但损坏的内容编码引起；六个传输字节均已送达。
const BAD_GZIP: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nContent-Encoding: gzip\r\nConnection: close\r\n\r\nbundle";
const MALFORMED: &[u8] =
    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\ninvalid\r\n";
const DENIED: &[u8] = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

fn isolated_loopback_bundle_test(test_name: &str) -> std::io::Result<bool> {
    const CHILD: &str = "CODEX_LOOPBACK_BUNDLE_TEST";
    if std::env::var(CHILD).as_deref() == Ok(test_name) {
        return Ok(true);
    }
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", test_name, "--nocapture"])
        .env(CHILD, test_name)
        .env("CODEX_TEST_ALLOW_HTTP_REMOTE_PLUGIN_BUNDLE_DOWNLOADS", "1")
        .env("NO_PROXY", "127.0.0.1,localhost,::1")
        .output()?;
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(false)
}

fn service_config(url: &str) -> RemotePluginServiceConfig {
    RemotePluginServiceConfig::new(
        url.to_owned(),
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        /*product_sku*/ None,
    )
}

// Accept exactly one fresh socket per expected GET. An extra retry sees a
// closed listener and fails with DownloadRequest, which no scenario accepts.
async fn serve(
    replies: &[&'static [u8]],
) -> std::io::Result<(String, tokio::task::JoinHandle<std::io::Result<()>>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/bundle?fixture=opaque", listener.local_addr()?);
    let replies = replies.to_vec();
    let server = tokio::spawn(async move {
        for reply in replies {
            let (mut socket, _) = listener.accept().await?;
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await?);
            }
            let request = std::str::from_utf8(&request)
                .expect("ASCII GET")
                .to_ascii_lowercase();
            assert!(request.starts_with("get /bundle?fixture=opaque "));
            assert!(!request.contains("\r\nauthorization:"));
            assert!(!request.contains("\r\nx-openai-agent-assertion:"));
            assert!(!request.contains("\r\nrange:"));
            socket.write_all(reply).await?;
            socket.shutdown().await?;
        }
        Ok(())
    });
    Ok((url, server))
}

#[tokio::test]
async fn interrupted_body_restarts_the_entire_get_once() -> Result<(), Box<dyn std::error::Error>> {
    if !isolated_loopback_bundle_test(
        "remote_bundle::retry_tests::interrupted_body_restarts_the_entire_get_once",
    )? {
        return Ok(());
    }
    let (url, server) = serve(&[INTERRUPTED, COMPLETE]).await?;
    let config = service_config(&url);
    let bytes = download_remote_plugin_bundle_with_limit(&config, &url, /*max_bytes*/ 6).await?;
    assert_eq!(bytes, b"bundle");
    tokio::time::timeout(Duration::from_secs(5), server).await???;
    Ok(())
}

#[tokio::test]
async fn status_size_and_corrupt_encoding_do_not_retry() -> Result<(), Box<dyn std::error::Error>> {
    if !isolated_loopback_bundle_test(
        "remote_bundle::retry_tests::status_size_and_corrupt_encoding_do_not_retry",
    )? {
        return Ok(());
    }
    for reply in [DENIED, COMPLETE, MALFORMED, BAD_GZIP] {
        let (url, server) = serve(&[reply]).await?;
        let config = service_config(&url);
        let err = download_remote_plugin_bundle_with_limit(
            &config,
            &url,
            /*max_bytes*/ if reply == COMPLETE { 5 } else { 64 },
        )
        .await
        .expect_err("HTTP denial, oversized download or invalid chunk");
        if reply == MALFORMED || reply == BAD_GZIP {
            assert!(matches!(
                err,
                RemotePluginBundleInstallError::DownloadBody { .. }
            ));
        } else if reply == DENIED {
            assert!(matches!(
                err,
                RemotePluginBundleInstallError::DownloadStatus {
                    status: StatusCode::FORBIDDEN,
                    ..
                }
            ));
        } else {
            assert!(matches!(
                err,
                RemotePluginBundleInstallError::DownloadTooLarge { .. }
            ));
        }
        tokio::time::timeout(Duration::from_secs(5), server).await???;
    }
    Ok(())
}

#[tokio::test]
async fn failed_retry_and_digest_mismatch_never_stage_an_install()
-> Result<(), Box<dyn std::error::Error>> {
    if !isolated_loopback_bundle_test(
        "remote_bundle::retry_tests::failed_retry_and_digest_mismatch_never_stage_an_install",
    )? {
        return Ok(());
    }
    let signing: JsonValue = serde_json::from_str(include_str!(
        "../../plugin-archive-verification/testdata/plugin_archive_signing_v1.json"
    ))?;
    for replies in [
        &[INTERRUPTED, INTERRUPTED][..],
        &[INTERRUPTED, COMPLETE],
        &[COMPLETE],
    ] {
        let (url, server) = serve(replies).await?;
        let config = service_config(&url);
        let download = serde_json::from_value(serde_json::json!({
            "bundle_download_url": url,
            "signing": signing["signing"],
        }))?;
        let bundle = validate_remote_plugin_bundle(
            "plugins~Plugin_00000000000000000000000000000000",
            REMOTE_GLOBAL_MARKETPLACE_NAME,
            RemotePluginScope::Global,
            "sample",
            Some("1.0.0"),
            &download,
            /*app_manifest*/ None,
        )?;
        let home = tempfile::tempdir()?;
        let writer = RemoteCacheGate::new(home.path().to_path_buf())
            .acquire()
            .await?;
        let err =
            download_and_install_remote_plugin_bundle(&config, /*auth*/ None, &writer, bundle)
                .await
                .expect_err("unreadable or mismatched archive cannot be installed");
        assert!(!format!("{err:?}").contains("opaque"));
        if replies.last() == Some(&INTERRUPTED) {
            assert!(matches!(
                err,
                RemotePluginBundleInstallError::DownloadBody { .. }
            ));
        } else {
            assert!(matches!(
                err,
                RemotePluginBundleInstallError::ArchiveVerification {
                    source: ArchiveVerificationFailure::DigestMismatch,
                    ..
                }
            ));
        }
        assert!(fs::read_dir(home.path())?.next().is_none());
        tokio::time::timeout(Duration::from_secs(5), server).await???;
    }
    Ok(())
}
