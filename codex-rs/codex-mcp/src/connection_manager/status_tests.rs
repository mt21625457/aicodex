//! 同一线程的状态页只加入当前身份下已经启动的握手。

use super::*;

fn test_status_manager(client: AsyncManagedClient, dynamic: bool) -> McpConnectionSet {
    let mut config = reusable_server_config("https://docs.invalid/mcp");
    // 空占位使身份解析不访问宿主 OAuth 存储。传输完全由进程内的受控 future 提供。
    if !dynamic
        && let McpServerTransportConfig::StreamableHttp {
            bearer_token_env_var,
            http_headers,
            ..
        } = &mut config.transport
    {
        *bearer_token_env_var = None;
        *http_headers = Some(HashMap::from([(
            "Authorization".to_string(),
            String::new(),
        )]));
    }
    let mut manager = McpConnectionSet::empty(/*prefix_mcp_tool_names*/ true);
    manager.insert_test_client("docs", client);
    let connection = test_status_connection(&mut manager);
    connection.identity = Some(reusable_server_identity(
        "docs",
        &config,
        &reusable_server_runtime_context(),
    ));
    manager
}

fn test_status_connection(manager: &mut McpConnectionSet) -> &mut McpServerConnection {
    let view = manager
        .servers
        .get_mut(&McpServerKey::unscoped("docs"))
        .expect("test server");
    Arc::get_mut(&mut view.connection).expect("single owner")
}

#[tokio::test]
async fn status_page_joins_in_flight_initialize_and_reads_its_tools() {
    let key = McpServerKey::unscoped("docs");
    let (pending, started, release) = create_gated_async_managed_client(
        create_test_managed_client(vec![create_test_tool("docs", "echo")]).await,
    );
    let manager = test_status_manager(pending, /*dynamic*/ false);
    let startup = manager.wait_for_server_startup(&key);
    tokio::pin!(startup);
    assert!(futures::poll!(&mut startup).is_pending());
    started.await.expect("thread initiated the handshake");

    // 状态页按此判定筛出仍需另建临时连接的服务。命中时必须等到同一份目录发布。
    assert!(
        manager
            .has_reusable_status_catalog(&key, OAuthCredentialsStoreMode::default())
            .await
    );
    let snapshot = crate::mcp::collect_mcp_server_status_snapshot_from_manager(
        &manager,
        HashMap::new(),
        HashSet::from([key.clone()]),
        crate::McpSnapshotDetail::ToolsAndAuthOnly,
    );
    tokio::pin!(snapshot);
    assert!(futures::poll!(&mut snapshot).is_pending());
    release.send(()).expect("complete thread startup");
    assert!(startup.await);
    let snapshot = snapshot.await;
    assert!(snapshot.tools_by_server[&key].contains_key("echo"));
    assert!(snapshot.tools_errors.is_empty());
}

#[tokio::test]
async fn status_page_excludes_dynamic_dormant_cancelled_and_failed_connections() {
    let key = McpServerKey::unscoped("docs");
    let (pending, mut started, _release) =
        create_gated_async_managed_client(create_test_managed_client(Vec::new()).await);
    let dynamic = test_status_manager(pending.clone(), /*dynamic*/ true);
    assert!(
        !dynamic
            .has_reusable_status_catalog(&key, OAuthCredentialsStoreMode::default())
            .await
    );

    let mut manager = test_status_manager(pending, /*dynamic*/ false);
    let trigger = tokio::sync::watch::channel(false).0;
    test_status_connection(&mut manager).startup_trigger = Some(trigger.clone());
    assert!(
        !manager
            .has_reusable_status_catalog(&key, OAuthCredentialsStoreMode::default())
            .await
    );
    assert!(!*trigger.borrow());
    assert!(matches!(
        started.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    trigger.send_replace(true);
    assert!(
        manager
            .has_reusable_status_catalog(&key, OAuthCredentialsStoreMode::default())
            .await
    );
    test_status_connection(&mut manager)
        .client
        .cancel_token
        .cancel();
    assert!(
        !manager
            .has_reusable_status_catalog(&key, OAuthCredentialsStoreMode::default())
            .await
    );

    let client = &mut test_status_connection(&mut manager).client;
    client.cancel_token = CancellationToken::new();
    client.client = futures::future::ready(Err(StartupOutcomeError::from(anyhow!("failed"))))
        .boxed()
        .shared();
    assert!(client.client().await.is_err());
    assert!(
        !manager
            .has_reusable_status_catalog(&key, OAuthCredentialsStoreMode::default())
            .await
    );
}
