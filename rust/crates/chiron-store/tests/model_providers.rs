//! 模型 Provider 注册表存储测试：CRUD、校验、默认约束与无明文密钥边界。

use chiron_store::{
    NewProvider, PROVIDER_KIND_OPENAI_COMPATIBLE, ProviderKind, ProviderUpdate, SqliteStore,
    StoreError,
};

#[test]
fn create_list_update_default_delete_round_trip() {
    let store = SqliteStore::open_in_memory().expect("open store");
    let first = store
        .create_provider(
            NewProvider::new("  Primary  ", " http://127.0.0.1:8080/v1 ", [" m-a ", "m-b", "m-a", ""])
                .with_api_key_env("PRIMARY_API_KEY"),
        )
        .expect("create first provider");
    assert!(first.id.starts_with("prov_"));
    assert_eq!(first.name, "Primary");
    assert_eq!(first.kind, ProviderKind::OpenAiCompatible);
    assert_eq!(first.kind.as_str(), PROVIDER_KIND_OPENAI_COMPATIBLE);
    assert_eq!(first.base_url, "http://127.0.0.1:8080/v1");
    assert_eq!(first.api_key_env.as_deref(), Some("PRIMARY_API_KEY"));
    assert_eq!(first.models, vec!["m-a", "m-b"]);
    assert_eq!(first.default_model, "m-a");
    assert!(first.enabled);
    assert!(!first.is_default);
    assert!(first.created_at > 0);
    assert_eq!(first.updated_at, first.created_at);

    let second = store
        .create_provider(
            NewProvider::new("Bravo", "http://127.0.0.1:8081/v1", ["m-c"])
                .with_default_model("m-c"),
        )
        .expect("create second provider");
    assert_eq!(second.api_key_env, None);
    assert_eq!(second.default_model, "m-c");

    let listed = store.list_providers().expect("list providers");
    assert_eq!(
        listed.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
        vec!["Bravo", "Primary"],
        "list is ordered by name_key when nothing is default"
    );

    // 设默认：先清除旧默认，再设置新默认；同时只允许一个默认。
    let bravo_default = store
        .set_default_provider(&second.id)
        .expect("set default")
        .expect("provider exists");
    assert!(bravo_default.is_default);
    assert_eq!(store.get_default_provider().unwrap().unwrap().id, second.id);
    let primary_after = store.get_provider(&first.id).unwrap().unwrap();
    assert!(!primary_after.is_default);

    // 幂等重复设置默认不改变记录。
    let again = store
        .set_default_provider(&second.id)
        .expect("set default again")
        .expect("provider exists");
    assert_eq!(again, bravo_default);

    // 默认 Provider 不能被禁用；先切默认再禁用。
    let update_disabled = ProviderUpdate {
        name: "Bravo".to_owned(),
        kind: ProviderKind::OpenAiCompatible,
        base_url: "http://127.0.0.1:8081/v1".to_owned(),
        api_key_env: None,
        models: vec!["m-c".to_owned()],
        default_model: Some("m-c".to_owned()),
        enabled: false,
    };
    assert!(matches!(
        store.update_provider(&second.id, update_disabled.clone()),
        Err(StoreError::Conflict(_))
    ));
    assert!(store.get_provider(&second.id).unwrap().unwrap().enabled);

    // 切换默认到 Primary 后，Bravo 可以禁用。
    store
        .set_default_provider(&first.id)
        .expect("switch default")
        .expect("provider exists");
    let disabled = store
        .update_provider(&second.id, update_disabled)
        .expect("disable non-default")
        .expect("provider exists");
    assert!(!disabled.enabled);
    assert!(!disabled.is_default);
    assert!(matches!(
        store.set_default_provider(&second.id),
        Err(StoreError::Conflict(_))
    ));

    // 全量更新最后一个可用字段，并检查 default_model 缺省回落到第一项。
    let renamed = store
        .update_provider(
            &first.id,
            ProviderUpdate {
                name: "Primary Renamed".to_owned(),
                kind: ProviderKind::OpenAiCompatible,
                base_url: "http://127.0.0.1:9090/v1".to_owned(),
                api_key_env: Some("RENAMED_KEY".to_owned()),
                models: vec!["x".to_owned(), "y".to_owned()],
                default_model: None,
                enabled: true,
            },
        )
        .expect("update")
        .expect("provider exists");
    assert_eq!(renamed.name, "Primary Renamed");
    assert_eq!(renamed.base_url, "http://127.0.0.1:9090/v1");
    assert_eq!(renamed.api_key_env.as_deref(), Some("RENAMED_KEY"));
    assert_eq!(renamed.models, vec!["x", "y"]);
    assert_eq!(renamed.default_model, "x");
    assert!(renamed.is_default, "is_default is preserved by update");

    // 更新不存在的 id 为 Ok(None)。
    assert!(
        store
            .update_provider(
                "prov_missing",
                ProviderUpdate {
                    name: "Missing".to_owned(),
                    kind: ProviderKind::OpenAiCompatible,
                    base_url: "http://127.0.0.1:1/v1".to_owned(),
                    api_key_env: None,
                    models: vec!["m".to_owned()],
                    default_model: None,
                    enabled: true,
                },
            )
            .expect("update missing")
            .is_none()
    );
    assert!(store.set_default_provider("prov_missing").unwrap().is_none());

    // 删除默认 Provider 后没有默认；重复删除返回 false。
    assert!(store.delete_provider(&first.id).expect("delete default"));
    assert!(store.get_default_provider().unwrap().is_none());
    assert!(!store.delete_provider(&first.id).expect("delete again"));
    assert!(store.get_provider(&first.id).unwrap().is_none());
    assert_eq!(store.list_providers().unwrap().len(), 1);
}

#[test]
fn invalid_inputs_and_conflicts_are_rejected_without_overwriting() {
    let store = SqliteStore::open_in_memory().expect("open store");
    let existing = store
        .create_provider(NewProvider::new(
            "Existing",
            "http://127.0.0.1:8080/v1",
            ["m"],
        ))
        .expect("seed provider");

    // 大小写不敏感重名（Conflict）。
    assert!(matches!(
        store.create_provider(NewProvider::new(
            "  existing ",
            "http://127.0.0.1:8082/v1",
            ["m"]
        )),
        Err(StoreError::Conflict(_))
    ));

    let invalid_name = [
        "".to_owned(),
        "   ".to_owned(),
        "x".repeat(101),
        "bad\0name".to_owned(),
    ];
    for name in invalid_name {
        assert!(
            matches!(
                store.create_provider(NewProvider::new(
                    name,
                    "http://127.0.0.1:8082/v1",
                    ["m"]
                )),
                Err(StoreError::InvalidInput(_))
            ),
            "invalid provider name must be rejected"
        );
    }

    let invalid_urls = vec![
        String::new(),
        "   ".to_owned(),
        "http://127.0.0.1:8082/v1 with space".to_owned(),
        "http://127.0.0.1:8082/v1\nnext".to_owned(),
        format!("http://127.0.0.1/{}/v1", "a".repeat(2100)),
    ];
    for base_url in invalid_urls {
        assert!(
            matches!(
                store.create_provider(NewProvider::new(
                    "Valid Name",
                    &base_url,
                    ["m"]
                )),
                Err(StoreError::InvalidInput(_))
            ),
            "invalid base URL must be rejected: {base_url:?}"
        );
    }

    let too_long_env = "A".repeat(65);
    let invalid_envs = vec![
        "sk-live-secret-0123456789",
        "my_api_key",
        "lowercase",
        "1STARTS_WITH_DIGIT",
        "HAS-DASH",
        "HAS SPACE",
        too_long_env.as_str(),
    ];
    for env in invalid_envs {
        let new = NewProvider::new("Valid Name", "http://127.0.0.1:8082/v1", ["m"])
            .with_api_key_env(env);
        assert!(
            matches!(store.create_provider(new), Err(StoreError::InvalidInput(_))),
            "non-env credential reference must be rejected: {env:?}"
        );
    }
    // 显然像密钥的内容永远不会被存储；环境变量名本身可以保存。
    assert_eq!(store.list_providers().unwrap().len(), 1);
    assert!(
        store
            .create_provider(
                NewProvider::new("Env Ref", "http://127.0.0.1:8082/v1", ["m"])
                    .with_api_key_env("CHIRON_PROVIDER_TEST_KEY")
            )
            .is_ok()
    );

    let invalid_models: [Vec<&str>; 2] = [vec![], vec!["   ", ""]];
    for models in invalid_models {
        assert!(
            matches!(
                store.create_provider(NewProvider::new(
                    "Bad Models",
                    "http://127.0.0.1:8082/v1",
                    models.clone()
                )),
                Err(StoreError::InvalidInput(_))
            ),
            "invalid model list must be rejected: {models:?}"
        );
    }
    let too_long_model = "m".repeat(201);
    assert!(matches!(
        store.create_provider(NewProvider::new(
            "Bad Model",
            "http://127.0.0.1:8082/v1",
            [too_long_model]
        )),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.create_provider(
            NewProvider::new("Bad Default", "http://127.0.0.1:8082/v1", ["m"])
                .with_default_model("not-in-list")
        ),
        Err(StoreError::InvalidInput(_))
    ));
    let too_many_models: Vec<String> = (0..33).map(|index| format!("model-{index}")).collect();
    assert!(matches!(
        store.create_provider(NewProvider::new(
            "Too Many Models",
            "http://127.0.0.1:8082/v1",
            too_many_models
        )),
        Err(StoreError::InvalidInput(_))
    ));

    // 失败的创建/更新不覆盖已有记录，也不产生新行。
    assert!(
        store
            .update_provider(
                &existing.id,
                ProviderUpdate {
                    name: "valid-2".to_owned(),
                    kind: ProviderKind::OpenAiCompatible,
                    base_url: "not a url".to_owned(),
                    api_key_env: None,
                    models: vec!["m".to_owned()],
                    default_model: Some("nope".to_owned()),
                    enabled: true,
                },
            )
            .is_err()
    );
    let unchanged = store.get_provider(&existing.id).unwrap().unwrap();
    assert_eq!(unchanged.name, "Existing");
    assert_eq!(unchanged.base_url, "http://127.0.0.1:8080/v1");
    assert_eq!(store.list_providers().unwrap().len(), 2);
}
