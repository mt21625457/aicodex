#![cfg(test)]

use super::*;
use crate::protocol::FsConditionalWriteFileParams;
use crate::protocol::FsConditionalWritePrecondition;
use crate::protocol::FsReadFileBlockParams;
use crate::protocol::FsReadFileBlockResponse;
use crate::protocol::FsReadFileParams;
use crate::protocol::FsReadFileResponse;
use codex_utils_path_uri::PathUri;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn helper_serves_framed_reads_and_a_final_eof_request() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let mut input = Vec::new();
    for name in ["first", "second"] {
        let file = directory.path().join(name);
        std::fs::write(&file, name)?;
        if !input.is_empty() {
            input.push(b'\n');
        }
        serde_json::to_writer(
            &mut input,
            &FsHelperRequest::ReadFile(FsReadFileParams {
                path: PathUri::from_host_native_path(file)?,
                follow_symlinks: None,
                sandbox: None,
            }),
        )?;
    }
    let mut output = Vec::new();
    serve(input.as_slice(), &mut output)
        .await
        .map_err(anyhow::Error::from_boxed)?;
    let responses = std::str::from_utf8(&output)?
        .lines()
        .map(serde_json::from_str::<FsHelperResponse>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        responses,
        ["Zmlyc3Q=", "c2Vjb25k"].map(|data| FsHelperResponse::Ok(FsHelperPayload::ReadFile(
            FsReadFileResponse {
                data_base64: data.into()
            }
        )))
    );
    Ok(())
}

#[tokio::test]
async fn helper_reuses_block_reads_but_never_replays_conditional_writes() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let file = directory.path().join("sample");
    std::fs::write(&file, b"abcdef")?;
    let path = PathUri::from_host_native_path(file)?;
    let mut input = Vec::new();
    for offset in [0, 4] {
        serde_json::to_writer(
            &mut input,
            &FsHelperRequest::ReadFileBlock(FsReadFileBlockParams {
                path: path.clone(),
                offset,
                len: 4,
                sandbox: None,
            }),
        )?;
        input.push(b'\n');
    }
    let mut output = Vec::new();
    serve(input.as_slice(), &mut output)
        .await
        .map_err(anyhow::Error::from_boxed)?;
    let responses = std::str::from_utf8(&output)?
        .lines()
        .map(serde_json::from_str::<FsHelperResponse>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        responses,
        [(b"abcd".to_vec(), false), (b"ef".to_vec(), true)].map(|(bytes, eof)| {
            FsHelperResponse::Ok(FsHelperPayload::ReadFileBlock(FsReadFileBlockResponse {
                chunk: bytes.into(),
                eof,
            }))
        })
    );
    let write = FsHelperRequest::ConditionalWriteFile(FsConditionalWriteFileParams {
        path,
        data_base64: String::new(),
        precondition: FsConditionalWritePrecondition::MustNotExist,
        sandbox: None,
    });
    assert!(!write.is_read_only());
    Ok(())
}
