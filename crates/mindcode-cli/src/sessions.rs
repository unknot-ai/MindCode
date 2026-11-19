use mindcode_acp::{ext, Owners};
use mindcode_config::Paths;
use serde_json::json;
use std::time::Duration;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};
use tokio::time::{sleep, Instant};

pub async fn list(paths: &Paths, owners: &Owners) -> Result<(), String> {
    let records = mindcode_server::list_session_records(paths)?;
    if records.is_empty() {
        println!("没有保存的会话");
        return Ok(());
    }
    println!("SESSION\tSTATE\tHEARTBEAT\tUPDATED (UTC)\tWORKSPACE");
    for record in records {
        let status = super::status(owners, &record.session_id).await;
        let state = match &status {
            Some(status)
                if status
                    .compaction
                    .as_ref()
                    .is_some_and(|value| value["state"] == "started") =>
            {
                "COMPACTING"
            }
            Some(status) => status
                .task
                .as_ref()
                .map_or("IDLE", |task| task.status.as_str()),
            None if record.owner_active => "UNAVAILABLE",
            None if record.error.is_some() => "UNKNOWN",
            None => "STOPPED",
        };
        let updated = record
            .updated_ms
            .and_then(|ms| {
                OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000).ok()
            })
            .and_then(|date| date.format(&Rfc3339).ok())
            .unwrap_or_else(|| "-".into());
        let workspace = status
            .as_ref()
            .map(|status| status.workspace.clone())
            .or_else(|| record.workspace.map(|path| path.display().to_string()))
            .unwrap_or_else(|| "-".into());
        let heartbeat = if record.error.is_some() {
            "?"
        } else if record.heartbeat_enabled {
            "ON"
        } else {
            "OFF"
        };
        println!(
            "{}\t{state}\t{heartbeat}\t{updated}\t{workspace}",
            record.session_id
        );
        if let Some(error) = record.error {
            eprintln!("{}: {error}", record.session_id);
        }
    }
    Ok(())
}

pub async fn stop(paths: &Paths, owners: &Owners, id: &str) -> Result<(), String> {
    if !mindcode_acp::valid_session_id(id) {
        return Err(format!("invalid session id {id:?}"));
    }
    // A lock without a listening socket can be an owner that is still starting.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(stream) = owners.connect(id).await {
            let response = mindcode_acp::call_with_timeout(
                stream,
                &ext::wire(ext::SESSION_STOP),
                json!({"sessionId": id}),
                Duration::from_secs(30),
            ).await.map_err(|error| {
                if error.to_ascii_lowercase().contains("method not found") {
                    format!("会话 {id} 的服务不支持 session stop；请先通过原会话停止工作并关闭心跳，退出旧版本服务后再重试（{error}）")
                } else {
                    format!("停止会话 {id} 失败，尚未确认服务退出：{error}")
                }
            })?;
            if response.get("stopped").and_then(serde_json::Value::as_bool) != Some(true) {
                return Err(format!("会话 {id} 未确认停止"));
            }
            // Dropping the one-shot connection acknowledges the stop reply to
            // the owner. The lock is released only after the owner has exited.
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if mindcode_server::stop_stored_session(paths, id)? {
                    return Ok(());
                }
                if Instant::now() >= deadline {
                    return Err(format!("会话 {id} 的服务尚未释放会话锁，请稍后重试"));
                }
                sleep(Duration::from_millis(50)).await;
            }
        }
        if mindcode_server::stop_stored_session(paths, id)? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("会话 {id} 正在启动或服务无响应，尚未停止"));
        }
        sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mindcode_config::Profile;
    use std::fs;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    struct Fixture(Paths);

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(mindcode_acp::new_session_id());
            let paths = Paths {
                config_dir: root.join("config"),
                data_dir: root.join("data"),
            };
            fs::create_dir_all(paths.conversations()).unwrap();
            // A broken record is sufficient to identify an existing session;
            // stopping it must not need model configuration or valid history.
            fs::write(paths.conversations().join("s1.json"), "broken history").unwrap();
            Self(paths)
        }

        fn owners(&self) -> Owners {
            Owners {
                run_dir: self.0.run(),
                program: "/must-not-start-an-owner".into(),
                profile: Profile::Task,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.0.data_dir.parent().unwrap());
        }
    }

    #[tokio::test]
    async fn offline_stop_preserves_history_without_loading_configuration() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.0.data_dir.join("heartbeat")).unwrap();
        let heartbeat = fixture.0.data_dir.join("heartbeat/s1.json");
        fs::write(
            &heartbeat,
            serde_json::to_vec(&ext::HeartbeatStatus {
                enabled: true,
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        stop(&fixture.0, &fixture.owners(), "s1").await.unwrap();
        stop(&fixture.0, &fixture.owners(), "s1").await.unwrap();
        let saved: ext::HeartbeatStatus =
            serde_json::from_slice(&fs::read(heartbeat).unwrap()).unwrap();
        assert!(!saved.enabled);
        assert_eq!(
            fs::read_to_string(fixture.0.conversations().join("s1.json")).unwrap(),
            "broken history"
        );
        assert!(!fixture.0.config_dir.exists());
        assert!(stop(&fixture.0, &fixture.owners(), "../s1").await.is_err());
        assert!(stop(&fixture.0, &fixture.owners(), "missing")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn old_owner_rejection_does_not_modify_stored_data() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.0.run()).unwrap();
        let listener =
            UnixListener::bind(mindcode_acp::socket_path(&fixture.0.run(), "s1")).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            let request: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(request["method"], ext::wire(ext::SESSION_STOP));
            assert_eq!(request["params"]["sessionId"], "s1");
            write.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-32601,\"message\":\"Method not found\"}}\n").await.unwrap();
        });
        let error = stop(&fixture.0, &fixture.owners(), "s1").await.unwrap_err();
        assert!(error.contains("不支持 session stop"), "{error}");
        server.await.unwrap();
        assert_eq!(
            fs::read_to_string(fixture.0.conversations().join("s1.json")).unwrap(),
            "broken history"
        );
        assert!(!fixture.0.data_dir.join("heartbeat/s1.json").exists());
    }

    #[tokio::test]
    async fn stop_closes_its_connection_and_waits_for_the_owner_lock() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let fixture = Fixture::new();
        fs::create_dir_all(fixture.0.run()).unwrap();
        let lock = fs::File::create(mindcode_acp::lock_path(&fixture.0.run(), "s1")).unwrap();
        lock.try_lock().unwrap();
        let listener =
            UnixListener::bind(mindcode_acp::socket_path(&fixture.0.run(), "s1")).unwrap();
        let disconnected = Arc::new(AtomicBool::new(false));
        let observed = disconnected.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            lines.next_line().await.unwrap().unwrap();
            write
                .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"stopped\":true}}\n")
                .await
                .unwrap();
            assert!(lines.next_line().await.unwrap().is_none());
            observed.store(true, Ordering::SeqCst);
            drop(lock);
        });
        stop(&fixture.0, &fixture.owners(), "s1").await.unwrap();
        assert!(disconnected.load(Ordering::SeqCst));
        server.await.unwrap();
        assert!(fixture.0.conversations().join("s1.json").exists());
        assert!(!mindcode_acp::socket_path(&fixture.0.run(), "s1").exists());
    }
}
