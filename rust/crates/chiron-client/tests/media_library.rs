#![cfg(not(target_arch = "wasm32"))]

//! Stub-server coverage for the media library client methods: folders (CRUD + cascade), tags
//! (CRUD + attach modes), list filters, move / copy (conflict policy), properties, content
//! download, shares (create / list / revoke), thumbnail 501, strict response parsing, and
//! 400 / 401 / 403 / 404 / 409 / 413 / 503 error mapping with token handling.
//!
//! No real gateway or database is used: every response is scripted, and the recorded requests
//! are asserted for method, target, body and bearer header.

mod support;

use chiron_client::{
    ChironClient, ClientConfig, ClientError, HttpChironClient, MediaAsset, MediaContent,
    MediaCopyConflict, MediaFolder, MediaFolderDeleted, MediaFolderUpdate, MediaProperties,
    MediaQuery, MediaShare, MediaShareCreated, MediaTag, MediaTagMode, UploadMediaRequest,
};
use serde_json::{Value, json};
use support::{StubResponse, StubServer};

const TOKEN: &str = "chiron_media_library_token_0123456789";
const PASSWORD: &str = "media-library-password";
const SHA: &str = "20957d098a89bd5aa571e3eb6fd33c71cada967603afe8e5870dbdf3a459c8aa";
const SECRET: &str = "server secret sk-do-not-show-012345 password=super-secret-value";
const TOKEN_HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn client_for_base(base: &str) -> HttpChironClient {
    HttpChironClient::new(ClientConfig::new(base).expect("valid gateway URL"))
        .expect("client initializes")
}

fn envelope(data: Value) -> String {
    json!({ "success": true, "data": data }).to_string()
}

fn auth_envelope() -> String {
    envelope(json!({
        "token": TOKEN,
        "user": {
            "id": "usr_1",
            "email": "alice@example.com",
            "name": "Owner",
            "role": "member",
            "tenant_id": 1,
            "password_set": true,
            "must_change_password": false
        }
    }))
}

fn error_body(code: &str) -> String {
    json!({
        "success": false,
        "code": code,
        "error": SECRET,
        "message": SECRET
    })
    .to_string()
}

fn folder_json(id: &str, name: &str, parent: Option<&str>) -> Value {
    json!({
        "id": id,
        "parentId": parent,
        "name": name,
        "createdAt": 1_700_000_000_000_i64,
        "updatedAt": 1_700_000_000_500_i64
    })
}

fn folder(id: &str, name: &str, parent: Option<&str>) -> MediaFolder {
    MediaFolder {
        id: id.to_owned(),
        parent_id: parent.map(str::to_owned),
        name: name.to_owned(),
        created_at: 1_700_000_000_000,
        updated_at: 1_700_000_000_500,
    }
}

fn tag_json(id: &str, name: &str) -> Value {
    json!({
        "id": id,
        "name": name,
        "createdAt": 1_700_000_000_000_i64,
        "updatedAt": 1_700_000_000_500_i64
    })
}

fn tag(id: &str, name: &str) -> MediaTag {
    MediaTag {
        id: id.to_owned(),
        name: name.to_owned(),
        created_at: 1_700_000_000_000,
        updated_at: 1_700_000_000_500,
    }
}

fn asset_json(
    id: &str,
    filename: &str,
    media_type: &str,
    size: u64,
    folder: Option<&str>,
) -> Value {
    json!({
        "id": id,
        "filename": filename,
        "mediaType": media_type,
        "size": size,
        "sha256": SHA,
        "createdAt": 1_700_000_000_000_i64,
        "folderId": folder
    })
}

fn asset(
    id: &str,
    filename: &str,
    media_type: &str,
    size: u64,
    folder: Option<&str>,
) -> MediaAsset {
    MediaAsset {
        id: id.to_owned(),
        filename: filename.to_owned(),
        media_type: media_type.to_owned(),
        size,
        sha256: SHA.to_owned(),
        created_at: 1_700_000_000_000,
        folder_id: folder.map(str::to_owned),
    }
}

fn list(items: Vec<Value>) -> String {
    let total = items.len();
    envelope(json!({ "items": items, "total": total }))
}

fn share_json(id: &str, media_id: &str, revoked: bool) -> Value {
    json!({
        "id": id,
        "mediaId": media_id,
        "createdAt": 1_700_000_000_000_i64,
        "expiresAt": 1_700_000_003_600_i64,
        "revokedAt": revoked.then_some(1_700_000_001_000_i64)
    })
}

fn share(id: &str, media_id: &str, revoked: bool) -> MediaShare {
    MediaShare {
        id: id.to_owned(),
        media_id: media_id.to_owned(),
        created_at: 1_700_000_000_000,
        expires_at: 1_700_000_003_600,
        revoked_at: revoked.then_some(1_700_000_001_000),
    }
}

fn properties_json() -> Value {
    json!({
        "id": "media_1",
        "filename": "notes.txt",
        "mime": "text/plain",
        "mediaType": "text/plain",
        "size": 5,
        "sha256": SHA,
        "folderId": "folder_2",
        "folderPath": ["Docs", "Inbox"],
        "tags": [tag_json("tag_1", "work"), tag_json("tag_2", "urgent")],
        "createdAt": 1_700_000_000_000_i64
    })
}

fn properties() -> MediaProperties {
    MediaProperties {
        id: "media_1".to_owned(),
        filename: "notes.txt".to_owned(),
        mime: "text/plain".to_owned(),
        media_type: "text/plain".to_owned(),
        size: 5,
        sha256: SHA.to_owned(),
        folder_id: Some("folder_2".to_owned()),
        folder_path: vec!["Docs".to_owned(), "Inbox".to_owned()],
        tags: vec![tag("tag_1", "work"), tag("tag_2", "urgent")],
        created_at: 1_700_000_000_000,
    }
}

fn assert_http(error: ClientError, status: u16, code: Option<&str>) {
    match error {
        ClientError::HttpStatus {
            status: actual,
            code: actual_code,
            message,
        } => {
            assert_eq!(actual, status);
            if let Some(code) = code {
                assert_eq!(actual_code.as_deref(), Some(code), "{actual_code:?}");
            }
            if let Some(message) = message {
                assert!(!message.contains("sk-do-not-show"), "{message}");
                assert!(!message.contains("super-secret-value"), "{message}");
            }
        }
        other => panic!("expected HTTP {status}, got {other:?}"),
    }
}

#[tokio::test]
async fn media_library_round_trip_covers_every_endpoint_and_body() {
    let created = json!({
        "share": share_json("share_1", "media_1", false),
        "token": TOKEN_HEX,
        "url": format!("/v1/media/share/{TOKEN_HEX}")
    });
    let server = StubServer::start(vec![
        // 0 login
        StubResponse::json(200, auth_envelope()),
        // 1 filtered list with folderId in the metadata
        StubResponse::json(
            200,
            envelope(json!({
                "items": [asset_json("media_1", "notes.txt", "text/plain", 5, Some("folder_1"))],
                "total": 1,
                "limit": 20,
                "offset": 0
            })),
        ),
        // 2 upload into a folder
        StubResponse::json(
            201,
            envelope(asset_json(
                "media_2",
                "note.txt",
                "text/plain",
                5,
                Some("folder_1"),
            )),
        ),
        // 3 list folders
        StubResponse::json(
            200,
            list(vec![
                folder_json("folder_1", "Docs", None),
                folder_json("folder_2", "Inbox", Some("folder_1")),
            ]),
        ),
        // 4 create folder
        StubResponse::json(
            201,
            envelope(folder_json("folder_1", "Docs", Some("folder_root"))),
        ),
        // 5 rename folder
        StubResponse::json(
            200,
            envelope(folder_json("folder_1", "Renamed", Some("folder_root"))),
        ),
        // 6 move folder to root
        StubResponse::json(200, envelope(folder_json("folder_1", "Renamed", None))),
        // 7 delete empty folder
        StubResponse::json(
            200,
            envelope(json!({ "deletedMedia": 0, "cascade": false })),
        ),
        // 8 cascade delete
        StubResponse::json(200, envelope(json!({ "deletedMedia": 3, "cascade": true }))),
        // 9 list tags
        StubResponse::json(
            200,
            list(vec![tag_json("tag_1", "work"), tag_json("tag_2", "urgent")]),
        ),
        // 10 create tag
        StubResponse::json(201, envelope(tag_json("tag_3", "new"))),
        // 11 rename tag
        StubResponse::json(200, envelope(tag_json("tag_2", "important"))),
        // 12 get asset tags
        StubResponse::json(
            200,
            list(vec![tag_json("tag_1", "work"), tag_json("tag_2", "urgent")]),
        ),
        // 13 add asset tags
        StubResponse::json(
            200,
            list(vec![tag_json("tag_1", "work"), tag_json("tag_2", "urgent")]),
        ),
        // 14 delete tag
        StubResponse::empty(204),
        // 15 properties
        StubResponse::json(200, envelope(properties_json())),
        // 16 download
        StubResponse::json(
            200,
            envelope(json!({
                "id": "media_1",
                "mediaType": "text/plain",
                "size": 5,
                "sha256": SHA,
                "dataBase64": "aGVsbG8="
            })),
        ),
        // 17 move
        StubResponse::json(
            200,
            envelope(asset_json(
                "media_1",
                "notes.txt",
                "text/plain",
                5,
                Some("folder_2"),
            )),
        ),
        // 18 copy
        StubResponse::json(
            201,
            envelope(asset_json("media_3", "notes.txt", "text/plain", 5, None)),
        ),
        // 19 create share
        StubResponse::json(201, envelope(created.clone())),
        // 20 list shares
        StubResponse::json(
            200,
            list(vec![
                share_json("share_1", "media_1", false),
                share_json("share_2", "media_1", true),
            ]),
        ),
        // 21 revoke share
        StubResponse::empty(204),
        // 22 thumbnail: honestly unsupported
        StubResponse::json(501, error_body("not_implemented")),
        // 23 list: 401 drops the token
        StubResponse::json(401, error_body("unauthorized")),
    ])
    .await;
    let client = client_for_base(&server.base_url());
    client
        .login("alice@example.com", PASSWORD)
        .await
        .expect("login");

    // 1. list filters + folderId metadata
    let query = MediaQuery::new()
        .with_media_type(Some("image/png"))
        .with_folder(Some("folder_1"))
        .with_tag(Some("work"))
        .with_query(Some("note"));
    let page = client.list_media(&query).await.expect("filtered list");
    assert_eq!(
        page.items,
        vec![asset(
            "media_1",
            "notes.txt",
            "text/plain",
            5,
            Some("folder_1")
        )]
    );
    assert_eq!(page.items[0].folder_id.as_deref(), Some("folder_1"));

    // 2. upload with folderId
    let request = UploadMediaRequest::from_bytes("note.txt", "text/plain", b"hello")
        .with_folder(Some("folder_1"));
    let uploaded = client
        .upload_media(&request)
        .await
        .expect("upload into folder");
    assert_eq!(uploaded.folder_id.as_deref(), Some("folder_1"));

    // 3. folders
    assert_eq!(
        client.list_folders().await.expect("folders"),
        vec![
            folder("folder_1", "Docs", None),
            folder("folder_2", "Inbox", Some("folder_1"))
        ]
    );
    assert_eq!(
        client
            .create_folder("Docs", Some("folder_root"))
            .await
            .expect("create"),
        folder("folder_1", "Docs", Some("folder_root"))
    );
    assert_eq!(
        client
            .update_folder("folder_1", &MediaFolderUpdate::rename("Renamed"))
            .await
            .expect("rename"),
        folder("folder_1", "Renamed", Some("folder_root"))
    );
    assert_eq!(
        client
            .update_folder("folder_1", &MediaFolderUpdate::move_to(None))
            .await
            .expect("move folder"),
        folder("folder_1", "Renamed", None)
    );
    assert_eq!(
        client
            .delete_folder("folder_1", false)
            .await
            .expect("delete empty"),
        MediaFolderDeleted {
            deleted_media: 0,
            cascade: false
        }
    );
    assert_eq!(
        client
            .delete_folder("folder_1", true)
            .await
            .expect("cascade"),
        MediaFolderDeleted {
            deleted_media: 3,
            cascade: true
        }
    );

    // 4. tags
    assert_eq!(
        client.list_tags().await.expect("tags"),
        vec![tag("tag_1", "work"), tag("tag_2", "urgent")]
    );
    assert_eq!(
        client.create_tag("New").await.expect("create tag"),
        tag("tag_3", "new")
    );
    assert_eq!(
        client
            .update_tag("tag_1", "Urgent")
            .await
            .expect("rename tag"),
        tag("tag_2", "important")
    );
    assert_eq!(
        client.get_media_tags("media_1").await.expect("asset tags"),
        vec![tag("tag_1", "work"), tag("tag_2", "urgent")]
    );
    let added = client
        .set_media_tags(
            "media_1",
            &["Work".to_owned(), "#Urgent".to_owned()],
            MediaTagMode::Add,
        )
        .await
        .expect("set tags");
    assert_eq!(added, vec![tag("tag_1", "work"), tag("tag_2", "urgent")]);
    client.delete_tag("tag_1").await.expect("delete tag");

    // 5. properties
    assert_eq!(
        client
            .get_media_properties("media_1")
            .await
            .expect("properties"),
        properties()
    );

    // 6. download real bytes
    assert_eq!(
        client.download_media("media_1").await.expect("download"),
        MediaContent {
            id: "media_1".to_owned(),
            media_type: "text/plain".to_owned(),
            size: 5,
            sha256: SHA.to_owned(),
            data: b"hello".to_vec(),
        }
    );

    // 7. move / copy
    assert_eq!(
        client
            .move_media("media_1", Some("folder_2"))
            .await
            .expect("move"),
        asset("media_1", "notes.txt", "text/plain", 5, Some("folder_2"))
    );
    let copied = client
        .copy_media("media_1", None, MediaCopyConflict::Overwrite)
        .await
        .expect("copy");
    assert_eq!(copied, asset("media_3", "notes.txt", "text/plain", 5, None));

    // 8. shares: plaintext token only in the create response
    let created = client
        .create_share("media_1", Some(3600))
        .await
        .expect("share");
    assert_eq!(
        created,
        MediaShareCreated {
            share: share("share_1", "media_1", false),
            token: TOKEN_HEX.to_owned(),
            url: format!("/v1/media/share/{TOKEN_HEX}"),
        }
    );
    let shares = client.list_shares().await.expect("shares");
    assert_eq!(
        shares,
        vec![
            share("share_1", "media_1", false),
            share("share_2", "media_1", true)
        ]
    );
    let serialized = serde_json::to_string(&shares).expect("serialize shares");
    assert!(
        !serialized.contains(TOKEN_HEX),
        "list metadata must not carry tokens"
    );
    assert!(!serialized.contains("token"), "{serialized}");
    client.revoke_share("share_1").await.expect("revoke");

    // 9. thumbnail is honestly unsupported
    let thumbnail = client
        .get_media_thumbnail("media_1")
        .await
        .expect_err("501");
    assert_http(thumbnail, 501, Some("not_implemented"));

    // 10. a 401 on a library call drops the token; the next call is local-only
    let unauthorized = client
        .get_media_properties("media_1")
        .await
        .expect_err("401");
    assert!(matches!(unauthorized, ClientError::Unauthenticated(_)));
    let local = client
        .list_media(&MediaQuery::new())
        .await
        .expect_err("token was dropped");
    assert!(matches!(local, ClientError::Unauthenticated(_)));

    let requests = server.requests();
    assert_eq!(
        requests.len(),
        24,
        "only the calls before the 401 hit the network"
    );
    assert_eq!(requests[0].target, "/v1/auth/session");
    assert_eq!(
        requests[1].target,
        "/v1/media?limit=20&offset=0&media_type=image%2Fpng&folder_id=folder_1&tag=work&query=note"
    );
    assert_eq!(
        requests[2].body_json(),
        json!({
            "filename": "note.txt",
            "mediaType": "text/plain",
            "dataBase64": "aGVsbG8=",
            "folderId": "folder_1"
        })
    );
    assert_eq!(requests[3].target, "/v1/media/folders");
    assert_eq!(requests[4].method, "POST");
    assert_eq!(requests[4].target, "/v1/media/folders");
    assert_eq!(
        requests[4].body_json(),
        json!({ "name": "Docs", "parentId": "folder_root" })
    );
    assert_eq!(requests[5].method, "PUT");
    assert_eq!(requests[5].target, "/v1/media/folders/folder_1");
    assert_eq!(requests[5].body_json(), json!({ "name": "Renamed" }));
    assert_eq!(requests[6].method, "PUT");
    assert_eq!(requests[6].body_json(), json!({ "parentId": null }));
    assert_eq!(requests[7].method, "DELETE");
    assert_eq!(requests[7].target, "/v1/media/folders/folder_1");
    assert_eq!(requests[8].method, "DELETE");
    assert_eq!(requests[8].target, "/v1/media/folders/folder_1?cascade=1");
    assert_eq!(requests[9].target, "/v1/media/tags");
    assert_eq!(requests[10].method, "POST");
    assert_eq!(requests[10].target, "/v1/media/tags");
    assert_eq!(requests[10].body_json(), json!({ "name": "New" }));
    assert_eq!(requests[11].method, "PUT");
    assert_eq!(requests[11].target, "/v1/media/tags/tag_1");
    assert_eq!(requests[11].body_json(), json!({ "name": "Urgent" }));
    assert_eq!(requests[12].target, "/v1/media/media_1/tags");
    assert_eq!(requests[13].method, "POST");
    assert_eq!(requests[13].target, "/v1/media/media_1/tags");
    assert_eq!(
        requests[13].body_json(),
        json!({ "tags": ["Work", "#Urgent"], "mode": "add" })
    );
    assert_eq!(requests[14].method, "DELETE");
    assert_eq!(requests[14].target, "/v1/media/tags/tag_1");
    assert_eq!(requests[15].target, "/v1/media/media_1/properties");
    assert_eq!(requests[16].target, "/v1/media/media_1/content?download=1");
    assert_eq!(requests[17].method, "POST");
    assert_eq!(requests[17].target, "/v1/media/media_1/move");
    assert_eq!(requests[17].body_json(), json!({ "folderId": "folder_2" }));
    assert_eq!(requests[18].method, "POST");
    assert_eq!(requests[18].target, "/v1/media/media_1/copy");
    assert_eq!(requests[18].body_json(), json!({ "conflict": "overwrite" }));
    assert_eq!(requests[19].method, "POST");
    assert_eq!(requests[19].target, "/v1/media/media_1/shares");
    assert_eq!(requests[19].body_json(), json!({ "ttlSeconds": 3600 }));
    assert_eq!(requests[20].target, "/v1/media/shares");
    assert_eq!(requests[21].method, "DELETE");
    assert_eq!(requests[21].target, "/v1/media/shares/share_1");
    assert_eq!(requests[22].target, "/v1/media/media_1/thumbnail");
    assert_eq!(requests[23].target, "/v1/media/media_1/properties");
    for recorded in &requests[1..] {
        assert_eq!(
            recorded.header("authorization"),
            Some(format!("Bearer {TOKEN}").as_str()),
            "{} {}",
            recorded.method,
            recorded.target
        );
    }
}

#[tokio::test]
async fn copy_body_always_carries_conflict_policy_and_optional_folder() {
    // Three scripted copy responses; only the request bodies are under test here.
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::json(
            201,
            envelope(asset_json(
                "media_2",
                "note.txt",
                "text/plain",
                5,
                Some("folder_1"),
            )),
        ),
        StubResponse::json(409, error_body("conflict")),
        StubResponse::json(
            201,
            envelope(asset_json(
                "media_3",
                "note (1).txt",
                "text/plain",
                5,
                Some("folder_1"),
            )),
        ),
    ])
    .await;
    let client = client_for_base(&server.base_url());
    client
        .login("alice@example.com", PASSWORD)
        .await
        .expect("login");
    client
        .copy_media("media_1", Some("folder_1"), MediaCopyConflict::Rename)
        .await
        .expect("rename copy");
    let conflict = client
        .copy_media("media_1", Some("folder_1"), MediaCopyConflict::Fail)
        .await
        .expect_err("fail policy conflict");
    assert_http(conflict, 409, Some("conflict"));
    client
        .copy_media("media_1", Some("folder_1"), MediaCopyConflict::Overwrite)
        .await
        .expect("overwrite copy");
    let requests = server.requests();
    assert_eq!(
        requests[1].body_json(),
        json!({ "folderId": "folder_1", "conflict": "rename" })
    );
    assert_eq!(
        requests[2].body_json(),
        json!({ "folderId": "folder_1", "conflict": "fail" })
    );
    assert_eq!(
        requests[3].body_json(),
        json!({ "folderId": "folder_1", "conflict": "overwrite" })
    );
}

#[tokio::test]
async fn library_errors_map_statuses_keep_the_token_and_redact_server_text() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        // 400 invalid folder name
        StubResponse::json(400, error_body("bad_request")),
        // 403 reader lacks chat:write
        StubResponse::json(403, error_body("forbidden")),
        // 404 foreign / missing asset
        StubResponse::json(404, error_body("not_found")),
        // 409 duplicate tag
        StubResponse::json(409, error_body("conflict")),
        // 413 over-limit upload
        StubResponse::json(413, error_body("payload_too_large")),
        // 503 service unavailable
        StubResponse::json(503, error_body("service_unavailable")),
        // a success after the errors proves the token was kept
        StubResponse::json(200, list(vec![tag_json("tag_1", "work")])),
    ])
    .await;
    let client = client_for_base(&server.base_url());
    client
        .login("alice@example.com", PASSWORD)
        .await
        .expect("login");

    assert_http(
        client.create_folder("", None).await.expect_err("400"),
        400,
        Some("bad_request"),
    );
    assert_http(
        client.create_folder("Docs", None).await.expect_err("403"),
        403,
        Some("forbidden"),
    );
    assert_http(
        client
            .get_media_properties("media_missing")
            .await
            .expect_err("404"),
        404,
        Some("not_found"),
    );
    assert_http(
        client.create_tag("work").await.expect_err("409"),
        409,
        Some("conflict"),
    );
    let upload = UploadMediaRequest::from_bytes("note.txt", "text/plain", b"hello");
    assert_http(
        client.upload_media(&upload).await.expect_err("413"),
        413,
        Some("payload_too_large"),
    );
    assert_http(
        client.list_shares().await.expect_err("503"),
        503,
        Some("service_unavailable"),
    );
    assert!(
        client.is_authenticated(),
        "non-401 errors must keep the stored token"
    );
    assert_eq!(
        client.list_tags().await.expect("token kept"),
        vec![tag("tag_1", "work")]
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 8);
    for recorded in &requests[1..] {
        assert_eq!(
            recorded.header("authorization"),
            Some(format!("Bearer {TOKEN}").as_str()),
            "{} {}",
            recorded.method,
            recorded.target
        );
    }
}

#[tokio::test]
async fn malformed_library_payloads_are_rejected_instead_of_displayed() {
    let bad_share = json!({
        "share": share_json("share_1", "media_1", false),
        "token": "short",
        "url": "/v1/media/share/short"
    });
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        // folders: total disagrees with the real item count
        StubResponse::json(
            200,
            envelope(json!({ "items": [folder_json("folder_1", "Docs", None)], "total": 2 })),
        ),
        // folders: duplicate ids
        StubResponse::json(
            200,
            list(vec![
                folder_json("folder_1", "Docs", None),
                folder_json("folder_1", "Other", None),
            ]),
        ),
        // folders: a folder that is its own parent
        StubResponse::json(
            200,
            envelope(json!({ "items": [folder_json("folder_1", "Docs", Some("folder_1"))], "total": 1 })),
        ),
        // folder delete: non-cascade must not report deleted media
        StubResponse::json(
            200,
            envelope(json!({ "deletedMedia": 1, "cascade": false })),
        ),
        // tags: empty name
        StubResponse::json(
            200,
            list(vec![tag_json("tag_1", "   ")]),
        ),
        // properties: mime disagrees with mediaType
        StubResponse::json(
            200,
            envelope({
                let mut value = properties_json();
                value["mime"] = json!("application/json");
                value
            }),
        ),
        // properties: a root asset cannot carry a folder path
        StubResponse::json(
            200,
            envelope({
                let mut value = properties_json();
                value["folderId"] = Value::Null;
                value
            }),
        ),
        // share created: token has the wrong length and URL does not match
        StubResponse::json(201, envelope(bad_share)),
        // share created: URL carries a different (well-formed) token
        StubResponse::json(
            201,
            envelope(json!({
                "share": share_json("share_1", "media_1", false),
                "token": TOKEN_HEX,
                "url": "/v1/media/share/ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
            })),
        ),
        // shares: token smuggled into the list must not make the list acceptable metadata
        StubResponse::json(
            200,
            envelope(json!({
                "items": [{ "id": "share_1", "mediaId": "media_1", "createdAt": 5, "expiresAt": 4 }],
                "total": 1
            })),
        ),
        // content: decoded size disagrees with the declared size
        StubResponse::json(
            200,
            envelope(json!({
                "id": "media_1",
                "mediaType": "text/plain",
                "size": 99,
                "sha256": SHA,
                "dataBase64": "aGVsbG8="
            })),
        ),
    ])
    .await;
    let client = client_for_base(&server.base_url());
    client
        .login("alice@example.com", PASSWORD)
        .await
        .expect("login");

    for error in [
        client.list_folders().await.expect_err("total mismatch"),
        client
            .list_folders()
            .await
            .expect_err("duplicate folder ids"),
        client.list_folders().await.expect_err("self parent"),
        client
            .delete_folder("folder_1", false)
            .await
            .expect_err("inconsistent cascade result"),
        client.list_tags().await.expect_err("empty tag name"),
        client
            .get_media_properties("media_1")
            .await
            .expect_err("mime mismatch"),
        client
            .get_media_properties("media_1")
            .await
            .expect_err("root with path"),
        client
            .create_share("media_1", None)
            .await
            .expect_err("bad token"),
        client
            .create_share("media_1", None)
            .await
            .expect_err("url mismatch"),
        client
            .list_shares()
            .await
            .expect_err("expired-before-created share"),
        client
            .download_media("media_1")
            .await
            .expect_err("size mismatch"),
    ] {
        assert!(
            matches!(error, ClientError::InvalidResponse(_)),
            "expected InvalidResponse, got {error:?}"
        );
    }
    assert_eq!(
        server.requests().len(),
        12,
        "one login plus one request per bad payload"
    );
}

#[tokio::test]
async fn invalid_upload_folder_is_rejected_locally_without_network() {
    let client = client_for_base("http://127.0.0.1:9");
    for folder_id in ["", "   ", "folder\0x"] {
        let request = UploadMediaRequest::from_bytes("note.txt", "text/plain", b"hello")
            .with_folder(Some(folder_id));
        let error = client
            .upload_media(&request)
            .await
            .expect_err("invalid folder");
        assert!(
            matches!(error, ClientError::Config(_)),
            "folder {folder_id:?}: expected Config, got {error:?}"
        );
    }
    assert!(
        MediaFolderUpdate::default().is_empty(),
        "an update without name or parent is empty"
    );
    assert!(!MediaFolderUpdate::move_to(None).is_empty());
    assert_eq!(MediaCopyConflict::default(), MediaCopyConflict::Rename);
    assert_eq!(MediaTagMode::default(), MediaTagMode::Set);
    assert_eq!(MediaCopyConflict::Fail.as_str(), "fail");
    assert_eq!(MediaTagMode::Remove.as_str(), "remove");
}
