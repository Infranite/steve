//! Hub-owned attachment storage. Execution scope is the frozen attempt prompt, not every file in
//! the workspace. Operation access resolves a Hub-owned start_turn or start_job command to that
//! same execution. A job attempt's frozen prompt is its `JobSpec` in `runtime_job_attempts`, and
//! its files must be of its job's workspace.
use super::node_tools::{authorize, internal};
use async_trait::async_trait;
use std::path::PathBuf;
use steve_node_api::*;
use steve_store::Store;

#[path = "node_uploads.rs"]
pub(crate) mod uploads;

pub struct NodeFiles {
    store: Store,
    node: NodeId,
    data_dir: PathBuf,
    reply_source: Option<(crate::deliveries::Service, std::sync::Weak<dyn Node>)>,
    upgrade_transfers: Option<std::sync::Arc<crate::nodes::transfer::TransferBoard>>,
    uploads: std::sync::Arc<std::sync::Mutex<uploads::Uploads>>,
}
impl NodeFiles {
    pub fn new(store: Store, node: NodeId, data_dir: PathBuf) -> Self {
        Self {
            store,
            node,
            data_dir,
            reply_source: None,
            upgrade_transfers: None,
            uploads: Default::default(),
        }
    }
    pub(crate) fn with_reply_source(
        mut self,
        svc: crate::deliveries::Service,
        node: std::sync::Arc<dyn Node>,
    ) -> Self {
        self.reply_source = Some((svc, std::sync::Arc::downgrade(&node)));
        self
    }
    pub(crate) fn with_upgrade_transfers(
        mut self,
        board: std::sync::Arc<crate::nodes::transfer::TransferBoard>,
    ) -> Self {
        self.upgrade_transfers = Some(board);
        self
    }
    fn execution(&self, access: FileAccess) -> ApiResult<ExecutionRef> {
        match access {
            FileAccess::Execution(exec) => Ok(exec),
            FileAccess::Operation { operation } => self
                .store
                .read(|r| {
                    steve_store::file_repo::operation_execution(
                        r,
                        self.node.as_str(),
                        operation.as_str(),
                    )
                })
                .map_err(internal)?
                .ok_or_else(denied),
        }
    }

    /// The workspace and frozen prompt an execution may read from: a live turn attempt
    /// ([`authorize`]) or a live job attempt of this Node (not finished, unknown or cancelled).
    fn grant(&self, exec: &ExecutionRef) -> ApiResult<(String, Vec<Part>)> {
        let (job, attempt) = match exec {
            ExecutionRef::Turn { .. } => {
                let (session, spec) = authorize(&self.store, &self.node, exec, true)?;
                return Ok((session.workspace_id, spec.run.prompt));
            }
            ExecutionRef::Job { job, attempt } => (job, attempt),
        };
        let inputs = self
            .store
            .read(|r| steve_store::tool_admission::job_execution(r, &self.node, job, attempt, true))
            .map_err(internal)?
            .ok_or_else(denied)?;
        if inputs.execution != *exec
            || inputs.spec.job != *job
            || inputs.spec.run.attempt != *attempt
        {
            return Err(denied());
        }
        Ok((inputs.workspace, inputs.spec.run.prompt))
    }
}

/// Keeps an image that has no file of its own (a module's or a channel's base64 block) as a
/// job-input artifact of `workspace`, so a job's prompt can name it: content-addressed (the same
/// bytes in the same workspace are one file) and stored like any attachment, under the same
/// retention. Node output images use the same content-addressed attachment storage.
pub fn job_input(
    store: &Store,
    data_dir: &std::path::Path,
    workspace: &str,
    mime: &str,
    bytes: &[u8],
) -> ApiResult<ArtifactRef> {
    use sha2::Digest as _;
    if !component(workspace) {
        return Err(Error::new(Code::Invalid, "bad workspace id"));
    }
    let sha = hex::encode(sha2::Sha256::digest(bytes));
    let id = format!(
        "fil_{}",
        &hex::encode(sha2::Sha256::digest(format!("{workspace}\0{sha}")))[..16]
    );
    let artifact = |mime: String| -> ApiResult<ArtifactRef> {
        Ok(ArtifactRef {
            id: ArtifactId::new(id.clone()).map_err(internal)?,
            sha256: Digest::new(format!("sha256:{sha}")).map_err(internal)?,
            size: bytes.len() as u64,
            mime,
        })
    };
    let path = data_dir
        .join("files")
        .join(workspace)
        .join(&sha[..2])
        .join(&id);
    let row = store.files().get(&id).map_err(internal)?;
    if let Some(row) = &row
        && (row.workspace_id != workspace
            || row.sha256 != sha
            || row.size != bytes.len() as i64
            || row.mime != mime)
    {
        return Err(internal("job input id taken by another file"));
    }
    if !crate::files::blob_matches(&path, bytes) {
        crate::files::write_blob(&path, bytes).map_err(internal)?;
    }
    match row {
        Some(row) => artifact(row.mime),
        None => {
            let ext = mime.strip_prefix("image/").unwrap_or("bin");
            let row = store
                .files()
                .create(&steve_store::NewFile {
                    id: id.clone(),
                    workspace_id: workspace.into(),
                    sha256: sha.clone(),
                    name: format!("job-input-{}.{ext}", &sha[..12]),
                    mime: mime.into(),
                    size: bytes.len() as i64,
                    created_by: "job".into(),
                })
                .or_else(|e| match store.files().get(&id) {
                    // the same input, kept by a concurrent call
                    Ok(Some(row)) if row.workspace_id == workspace && row.sha256 == sha => Ok(row),
                    _ => Err(internal(e)),
                })?;
            artifact(row.mime)
        }
    }
}
fn denied() -> Error {
    Error::new(Code::Forbidden, "artifact not granted to this execution")
}
fn component(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && !s.contains(['/', '\\', '\0'])
}
#[async_trait]
impl HubFiles for NodeFiles {
    async fn capture_reply(&self, q: ReplyCapture) -> ApiResult<String> {
        let (svc, source) = self
            .reply_source
            .as_ref()
            .ok_or_else(|| Error::new(Code::Unsupported, "reply capture unsupported"))?;
        let source = source
            .upgrade()
            .ok_or_else(|| Error::new(Code::Unavailable, "reply Node unavailable"))?;
        svc.capture_reply(&self.node, source.as_ref(), q).await
    }

    async fn fetch(
        &self,
        access: FileAccess,
        id: ArtifactId,
        offset: u64,
        max: u32,
    ) -> ApiResult<ReadChunk> {
        if max == 0 {
            return Err(Error::new(Code::Invalid, "nonzero read size required"));
        }
        // an upgrade's archive: granted to its operation, not to an execution
        if let FileAccess::Operation { operation } = &access
            && id
                .as_str()
                .starts_with(crate::nodes::upgrade::ARTIFACT_PREFIX)
        {
            let (store, dir, node, op, id, transfers) = (
                self.store.clone(),
                self.data_dir.clone(),
                self.node.clone(),
                operation.clone(),
                id.clone(),
                self.upgrade_transfers.clone(),
            );
            let (chunk, rate_bps) = tokio::task::spawn_blocking(move || {
                let chunk = crate::nodes::upgrade::read_chunk(
                    &store,
                    &dir,
                    &node,
                    &op,
                    &id,
                    offset,
                    max,
                    transfers.as_deref(),
                )?;
                let rate_bps = store
                    .read(|r| steve_store::nodes::upgrade_rate_limit(r, node.as_str()))
                    .map_err(internal)?;
                Ok::<_, Error>((chunk, rate_bps))
            })
            .await
            .map_err(internal)??;
            if let Some(board) = self.upgrade_transfers.as_ref() {
                let limit = rate_bps
                    .and_then(|b| u64::try_from(b).ok())
                    .and_then(std::num::NonZeroU64::new);
                board.sync_node_rate_limit(self.node.as_str(), limit);
                if !chunk.bytes.is_empty()
                    && let Some(wait) = board.pace_chunk(
                        self.node.as_str(),
                        steve_types::devices::NodeUpgradeTransferPath::Link,
                        chunk.bytes.len() as u64,
                        tokio::time::Instant::now(),
                    )
                    && !wait.is_zero()
                {
                    tokio::time::sleep(wait).await;
                }
            }
            return Ok(chunk);
        }
        let exec = self.execution(access)?;
        let (workspace, prompt) = self.grant(&exec)?;
        let artifact = prompt
            .iter()
            .find_map(|part| match part {
                Part::Image { artifact } | Part::File { artifact, .. } if artifact.id == id => {
                    Some(artifact)
                }
                _ => None,
            })
            .ok_or_else(denied)?;
        let row = self
            .store
            .files()
            .get(id.as_str())
            .map_err(internal)?
            // granted, but no longer on the Hub: asking again will not bring it back
            .ok_or_else(|| Error::new(Code::Conflict, "artifact gone from the hub"))?;
        if row.workspace_id != workspace
            || row.size < 0
            || row.size as u64 != artifact.size
            || format!("sha256:{}", row.sha256) != artifact.sha256.as_str()
            || row.mime != artifact.mime
            || row.sha256.len() != 64
            || !row.sha256.bytes().all(|b| b.is_ascii_hexdigit())
            || !component(&row.workspace_id)
            || !component(&row.id)
        {
            return Err(denied());
        }
        if offset > artifact.size {
            return Err(Error::new(Code::Invalid, "offset past EOF"));
        }
        // data/files/<workspace>/<sha256[..2]>/<id>: every part was checked above to be one plain path
        // component, so the path stays under data/files by construction
        let path = self
            .data_dir
            .join("files")
            .join(&row.workspace_id)
            .join(&row.sha256[..2])
            .join(&row.id);
        let size = artifact.size;
        // Blocking IO stays outside core/store locks. O_NOFOLLOW: the blob itself is never a link
        // (swapped in between checking and opening); O_NONBLOCK: a FIFO put in its place can't hang the
        // open. What was opened must still be a file of the granted size.
        tokio::task::spawn_blocking(move || {
            use std::io::{Read, Seek, SeekFrom};
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = match std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(&path)
            {
                Ok(f) => f,
                // the blob is gone from the Hub: it will not come back by asking again
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(Error::new(Code::Conflict, "artifact missing on the hub"));
                }
                Err(e) => return Err(internal(e)),
            };
            let meta = file.metadata().map_err(internal)?;
            if !meta.is_file() || meta.len() != size {
                return Err(Error::new(Code::Conflict, "artifact size changed"));
            }
            file.seek(SeekFrom::Start(offset)).map_err(internal)?;
            let len = (max.min(256 * 1024) as u64).min(size - offset) as usize;
            let mut bytes = vec![0; len];
            file.read_exact(&mut bytes).map_err(internal)?;
            Ok(ReadChunk {
                offset,
                eof: offset + len as u64 == size,
                bytes,
            })
        })
        .await
        .map_err(internal)?
    }
    async fn begin_upload(&self, b: BeginUpload) -> ApiResult<Transfer> {
        self.begin_image(b)
    }
    async fn upload(&self, b: BlobChunk) -> ApiResult<Transfer> {
        self.image_chunk(b)
    }
    async fn upload_status(&self, id: TransferId) -> ApiResult<TransferState> {
        self.image_status(id)
    }
    async fn finish_upload(&self, id: TransferId) -> ApiResult<ArtifactRef> {
        let this = Self {
            store: self.store.clone(),
            node: self.node.clone(),
            data_dir: self.data_dir.clone(),
            reply_source: None,
            upgrade_transfers: self.upgrade_transfers.clone(),
            uploads: self.uploads.clone(),
        };
        tokio::task::spawn_blocking(move || this.finish_image(id))
            .await
            .map_err(internal)?
    }
    async fn abort_upload(&self, id: TransferId) -> ApiResult<TransferState> {
        self.abort_image(id)
    }
}

#[cfg(test)]
mod tests {
    use super::super::node_tools::tests::fixture;
    use super::*;
    use steve_store::{StoreError, testkit::hub::node_files as fixture_db};

    #[tokio::test]
    async fn granted_chunks_and_workspace_isolation() {
        let bytes = b"attachment bytes";
        let digest = Digest::sha256(bytes);
        let id = ArtifactId::new("fil_test").unwrap();
        // Fixture's coordinator needs the file row before prompt planning: begin without attachments,
        // then freeze the granted descriptor in the stored spec, exactly what plan_in persists.
        let h = fixture(vec![]).await;
        let f = steve_store::NewFile {
            id: id.to_string(),
            workspace_id: "default".into(),
            sha256: digest.as_str()[7..].into(),
            name: "file.txt".into(),
            mime: "text/plain".into(),
            size: bytes.len() as i64,
            created_by: "test".into(),
        };
        h.store.files().create(&f).unwrap();
        let (_, mut spec) =
            authorize(&h.store, &NodeId::new("local").unwrap(), &h.exec, true).unwrap();
        spec.run.prompt.push(Part::File {
            artifact: ArtifactRef {
                id: id.clone(),
                sha256: digest.clone(),
                size: bytes.len() as u64,
                mime: f.mime.clone(),
            },
            name: f.name.clone(),
        });
        fixture_db::replace_turn_spec(&h.store, &spec).unwrap();
        let path = h.dir.path().join("files/default").join(&f.sha256[..2]);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join(&f.id), bytes).unwrap();
        let files = NodeFiles::new(
            h.store.clone(),
            NodeId::new("local").unwrap(),
            h.dir.path().into(),
        );
        let access = FileAccess::Execution(h.exec.clone());
        let first = files.fetch(access.clone(), id.clone(), 0, 4).await.unwrap();
        assert_eq!(first.bytes, b"atta");
        assert!(!first.eof);
        let last = files
            .fetch(access.clone(), id.clone(), 4, u32::MAX)
            .await
            .unwrap();
        assert!(last.eof);
        assert_eq!(last.bytes, &bytes[4..]);
        assert!(
            files
                .fetch(access.clone(), id.clone(), bytes.len() as u64, 1)
                .await
                .unwrap()
                .bytes
                .is_empty()
        );
        assert_eq!(
            files
                .fetch(access.clone(), id.clone(), 999, 1)
                .await
                .unwrap_err()
                .code,
            Code::Invalid
        );
        let op = h
            .store
            .read(|r| steve_store::node_turns::attempt(r, h.exec.attempt().as_str()))
            .unwrap()
            .unwrap()
            .operation;
        files
            .fetch(
                FileAccess::Operation {
                    operation: OperationId::new(op).unwrap(),
                },
                id.clone(),
                0,
                1,
            )
            .await
            .unwrap();
        assert_eq!(
            files
                .fetch(access.clone(), ArtifactId::new("fil_other").unwrap(), 0, 1)
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        fixture_db::file_workspace(&h.store, &f.id, "foreign").unwrap();
        assert_eq!(
            files
                .fetch(access.clone(), id.clone(), 0, 1)
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        fixture_db::file_workspace(&h.store, &f.id, "default").unwrap();
        std::fs::remove_file(path.join(&f.id)).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", path.join(&f.id)).unwrap();
        assert!(files.fetch(access.clone(), id.clone(), 0, 1).await.is_err());
        // a FIFO in its place neither hangs the read nor passes for the file
        std::fs::remove_file(path.join(&f.id)).unwrap();
        let fifo = std::ffi::CString::new(path.join(&f.id).to_string_lossy().as_bytes()).unwrap();
        // SAFETY: mkfifo(3) on a path in the test's own temp dir
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let r = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            files.fetch(access.clone(), id.clone(), 0, 1),
        )
        .await
        .expect("the open does not wait for a writer");
        assert_eq!(r.unwrap_err().code, Code::Conflict);
        // gone from the Hub (its blob, then its row): a conflict, which the Node does not retry
        std::fs::remove_file(path.join(&f.id)).unwrap();
        let e = files
            .fetch(access.clone(), id.clone(), 0, 1)
            .await
            .unwrap_err();
        assert_eq!(e.code, Code::Conflict, "{e:?}");
        fixture_db::remove_file(&h.store, &f.id).unwrap();
        let e = files.fetch(access, id, 0, 1).await.unwrap_err();
        assert_eq!(e.code, Code::Conflict, "{e:?}");
    }

    /// A job attempt reads the inputs its frozen prompt names, while it is live, and nothing else.
    #[tokio::test]
    async fn a_job_attempt_reads_its_own_inputs_only() {
        use steve_store::jobs::*;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(
            dir.path().join("steve.sqlite3"),
            steve_store::FnPublisher(|_| {}),
        )
        .unwrap();
        store.ensure_workspace().unwrap();
        let data = dir.path();
        let png = job_input(&store, data, "default", "image/png", b"png-bytes").unwrap();
        assert_eq!(
            job_input(&store, data, "default", "image/png", b"png-bytes").unwrap(),
            png,
            "the same bytes are one input"
        );
        assert_eq!(png.sha256, Digest::sha256(b"png-bytes"));
        let other = job_input(&store, data, "default", "image/png", b"other").unwrap();
        assert_ne!(other.id, png.id);
        let start = |job: &str, attempt: &str, op: &str, prompt: Vec<Part>| {
            let exec = ExecutionRef::Job {
                job: JobId::new(job).unwrap(),
                attempt: AttemptId::new(attempt).unwrap(),
            };
            let mut spec = steve_node_api::testkit::build::job(job, attempt, "看图");
            spec.run.prompt.extend(prompt);
            let (e, s) = (
                serde_json::to_value(&exec).unwrap(),
                serde_json::to_value(&spec).unwrap(),
            );
            store
                .write::<_, StoreError>(|tx| {
                    steve_store::node_jobs::create_job_in(
                        tx,
                        &NewJob {
                            id: job,
                            kind: JobKind::Think,
                            purpose: "answer",
                            workspace: "default",
                            node: "local",
                            thread_run: None,
                        },
                        &NewJobAttempt {
                            id: attempt,
                            ordinal: 0,
                            model: "m",
                            operation: op,
                            execution: &e,
                            spec: &s,
                            digest: "d",
                        },
                        &StartJob {
                            request: &serde_json::json!({}),
                            digest: "d",
                        },
                        1,
                    )
                })
                .unwrap();
            exec
        };
        let mine = start(
            "j_1",
            "a_1",
            "op_1",
            vec![Part::Image {
                artifact: png.clone(),
            }],
        );
        let theirs = start("j_2", "a_2", "op_2", vec![]);
        let files = NodeFiles::new(store.clone(), NodeId::new("local").unwrap(), data.into());
        let read = |access: FileAccess, id: &ArtifactId| {
            let (files, id) = (&files, id.clone());
            async move { files.fetch(access, id, 0, 1 << 20).await }
        };
        let c = read(FileAccess::Execution(mine.clone()), &png.id)
            .await
            .unwrap();
        assert_eq!((c.bytes.as_slice(), c.eof), (&b"png-bytes"[..], true));
        let op = FileAccess::Operation {
            operation: OperationId::new("op_1").unwrap(),
        };
        assert!(read(op.clone(), &png.id).await.is_ok());
        for (access, id) in [
            (FileAccess::Execution(mine.clone()), &other.id),
            (FileAccess::Execution(theirs), &png.id),
        ] {
            assert_eq!(read(access, id).await.unwrap_err().code, Code::Forbidden);
        }
        // a finished attempt reads nothing anymore
        store
            .write::<_, StoreError>(|tx| {
                steve_store::node_jobs::apply_attempt_in(
                    tx,
                    "a_1",
                    AttemptState::Finished,
                    None,
                    None,
                    2,
                )
            })
            .unwrap();
        assert_eq!(
            read(FileAccess::Execution(mine), &png.id)
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
    }
}
