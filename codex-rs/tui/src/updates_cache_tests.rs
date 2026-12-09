use super::*;
use crate::legacy_core::config::ConfigBuilder;
use pretty_assertions::assert_eq;
use tempfile::tempdir;

#[test]
fn unversioned_release_metadata_is_not_used_for_update_offers() {
    let codex_home = tempdir().expect("temp codex home");
    let version_file = codex_home.path().join(VERSION_FILENAME);
    std::fs::write(
        &version_file,
        r#"{"latest_version":"0.175.0","last_checked_at":"2026-12-09T00:00:00Z","dismissed_version":"0.175.0"}"#,
    )
    .expect("write existing cache file");

    assert!(read_current_version_info(&version_file).is_none());
    let previous = read_version_info(&version_file).expect("read existing dismissal");
    assert_eq!(previous.dismissed_version.as_deref(), Some("0.175.0"));

    let checked = VersionInfo {
        latest_version: "0.2.13".into(),
        release_metadata_revision: RELEASE_METADATA_REVISION,
        ..previous
    };
    std::fs::write(
        &version_file,
        serde_json::to_vec(&checked).expect("serialize checked release metadata"),
    )
    .expect("write checked release metadata");

    let cached = read_current_version_info(&version_file).expect("read current cache");
    assert_eq!(cached.latest_version, "0.2.13");
    assert_eq!(cached.dismissed_version.as_deref(), Some("0.175.0"));
}

#[tokio::test]
async fn dismiss_version_creates_cache_file_when_missing() {
    let codex_home = tempdir().expect("temp codex home");
    let config = ConfigBuilder::default()
        .codex_home(codex_home.path().to_path_buf())
        .build()
        .await
        .expect("load config");
    let version_file = version_filepath(&config);

    dismiss_version(&config, "999.0.0")
        .await
        .expect("dismiss version");

    let info = read_version_info(&version_file).expect("read version info");
    assert_eq!(info.last_checked_at, DateTime::<Utc>::UNIX_EPOCH);
    assert_eq!(
        (
            info.latest_version.as_str(),
            info.dismissed_version.as_deref()
        ),
        ("999.0.0", Some("999.0.0"))
    );
}
