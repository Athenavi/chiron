//! Media 页面里的媒体库管理组件（文件夹 / 标签 / 移动复制 / 属性 / 下载 / 分享 / 缩略图）。
//!
//! 本文件是 `pages::media` 的子模块，和 `MediaPage` / `MediaController` 共用同一个真实
//! [`MediaSource`](super::MediaSource)：所有状态都来自网关响应或真实错误，没有演示数据。
//!
//! # 真实行为
//!
//! - 文件夹：列表、创建（当前筛选是具体文件夹时创建为其子文件夹）、重命名、移动（父级 /
//!   根目录）、删除空文件夹、级联删除（两次确认，成功通知里显示服务端返回的真实
//!   `deletedMedia` 数量）；
//! - 标签：列表、创建、重命名、删除（确认）、按标签过滤；对当前资产按标签名添加 / 移除 /
//!   清空；
//! - 过滤：文件夹（全部 / 未归档 / 具体文件夹）、标签、文件名关键字与类型一起进入
//!   `MediaQuery` 并触发真实重新加载；
//! - 移动 / 复制：选择目标文件夹（根目录或具体文件夹）；复制必须选择 `rename` / `fail` /
//!   `overwrite`，`overwrite` 在发出请求前需要单独确认；
//! - 属性：`GET /properties` 的真实字段（filename / mime / size / sha256 / folder / tags /
//!   时间）；不显示或保存 storageKey / 内部路径；
//! - 下载：`GET /content?download=1` 的真实字节。Web 用真实 `data:` URL 触发浏览器下载；
//!   桌面端当前没有保存对话框接线，只提供复制文本 / Base64 与导出说明，不声称保存成功；
//! - 分享：选择 TTL（1 小时 / 1 天 / 7 天 / 30 天）创建只读分享；token 与 URL 只在创建
//!   响应中出现一次并展示到用户关闭或再次创建；列表只含元数据；可撤销；
//! - 缩略图：请求真实接口；网关返回 501 时明确显示"不支持"，不显示伪造图片；如果未来网关
//!   返回真实字节且资产是受支持图片类型，则渲染这些真实字节。
//!
//! # 401
//!
//! 每个 `apply_*` 在收到 401 分类时返回 `Some(MediaEvent::Unauthenticated)`，页面转发给宿主
//! 切到登录流程；其余错误只保留脱敏后的类别与状态码。

use std::sync::Arc;

use chiron_client::{
    ClientError, MEDIA_FOLDER_NAME_MAX_CHARS, MEDIA_SEARCH_MAX_CHARS, MEDIA_SHARE_MAX_TTL_SECONDS,
    MEDIA_SHARE_MIN_TTL_SECONDS, MEDIA_TAG_NAME_MAX_CHARS, MediaAsset, MediaContent,
    MediaCopyConflict, MediaFolder, MediaFolderDeleted, MediaFolderUpdate, MediaProperties,
    MediaShare, MediaShareCreated, MediaTag, MediaTagMode,
};
use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::component::input::InputState;
use gpui_kit::*;

use crate::components::{Button, ButtonSize, InputField, Pill, apply_type, color};
use crate::dsh_theme::DshPalette as Palette;
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_RADIUS_LG, DSH_RADIUS_XL, DSH_SPACE_6, DSH_SPACE_8, DSH_SPACE_10,
    DSH_SPACE_12, DSH_SPACE_16, DSH_TYPE_BASE_16_STRONG, DSH_TYPE_CODE_SMALL, DSH_TYPE_CONTROL,
    DSH_TYPE_MICRO, DSH_TYPE_MICRO_STRONG, DSH_TYPE_SMALL, DSH_TYPE_SMALL_STRONG,
};
use crate::i18n::Lang;
use crate::icons::{Icon, IconKind};

use super::{
    MediaController, MediaError, MediaErrorKind, MediaEvent, MediaLoad, MediaPage, MediaSource,
    MediaTextKey, error_text, format_bytes, format_timestamp, media_image_format, text,
};

// ---------------------------------------------------------------------------
// 状态类型（无 GPUI 依赖）
// ---------------------------------------------------------------------------

/// 异步资源加载阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryLoad<T> {
    /// 尚未加载。
    Idle,
    /// 正在加载。
    Loading,
    /// 已取得真实结果。
    Ready(T),
    /// 加载失败（脱敏后的错误）。
    Failed(MediaError),
}

impl<T> LibraryLoad<T> {
    /// 是否正在加载。
    pub fn is_loading(&self) -> bool {
        matches!(self, Self::Loading)
    }

    /// 已加载的成功值。
    pub fn ready(&self) -> Option<&T> {
        match self {
            Self::Ready(value) => Some(value),
            _ => None,
        }
    }

    /// 已加载的失败错误。
    pub fn error(&self) -> Option<&MediaError> {
        match self {
            Self::Failed(error) => Some(error),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// 测试：FakeSource（真实方法映射 + 可配置结果），无网络、无窗口
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};

    use chiron_client::{
        ClientError, MediaAsset, MediaContent, MediaCopyConflict, MediaFolder, MediaFolderDeleted,
        MediaFolderUpdate, MediaPage as MediaPageData, MediaProperties, MediaQuery, MediaShare,
        MediaShareCreated, MediaTag, MediaTagMode, UploadMediaRequest,
    };

    use super::super::MediaFuture;
    use super::{
        DownloadPhase, DownloadedMedia, FolderEdit, LT, LibraryActionKind, LibraryActionPhase,
        LibraryConfirm, LibraryFormProblem, LibraryLoad, LibraryOutcome, MediaController,
        MediaError, MediaErrorKind, MediaEvent, MediaPage, MediaSource, PendingAction,
        PropertiesPhase, TagEdit, ThumbnailPhase, base64_encode, execute_pending,
        library_problem_text, library_text,
    };
    use crate::dsh_theme::dsh_theme_for;
    use crate::i18n::Lang;
    use crate::theme::ThemeName;

    const SHA: &str = "20957d098a89bd5aa571e3eb6fd33c71cada967603afe8e5870dbdf3a459c8aa";
    const TOKEN_HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const SECRET: &str = "server secret /srv/private-root sk-do-not-show-012345";
    const T0: i64 = 1_700_000_000_000;

    fn http(status: u16, code: &str) -> ClientError {
        ClientError::HttpStatus {
            status,
            code: Some(code.to_owned()),
            message: Some(SECRET.to_owned()),
        }
    }

    fn mapped(status: u16, code: &str) -> MediaError {
        MediaError::from_client(&http(status, code))
    }

    fn folder(id: &str, name: &str, parent: Option<&str>) -> MediaFolder {
        MediaFolder {
            id: id.to_owned(),
            parent_id: parent.map(str::to_owned),
            name: name.to_owned(),
            created_at: T0,
            updated_at: T0 + 500,
        }
    }

    fn tag(id: &str, name: &str) -> MediaTag {
        MediaTag {
            id: id.to_owned(),
            name: name.to_owned(),
            created_at: T0,
            updated_at: T0 + 500,
        }
    }

    fn asset(id: &str, filename: &str, folder: Option<&str>) -> MediaAsset {
        MediaAsset {
            id: id.to_owned(),
            filename: filename.to_owned(),
            media_type: "text/plain".to_owned(),
            size: 5,
            sha256: SHA.to_owned(),
            created_at: T0,
            folder_id: folder.map(str::to_owned),
        }
    }

    fn content(bytes: &[u8]) -> MediaContent {
        MediaContent {
            id: "media_1".to_owned(),
            media_type: "text/plain".to_owned(),
            size: bytes.len() as u64,
            sha256: SHA.to_owned(),
            data: bytes.to_vec(),
        }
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
            created_at: T0,
        }
    }

    fn share(id: &str, media_id: &str, revoked: bool) -> MediaShare {
        MediaShare {
            id: id.to_owned(),
            media_id: media_id.to_owned(),
            created_at: T0,
            expires_at: T0 + 3_600_000,
            revoked_at: revoked.then_some(T0 + 1_000),
        }
    }

    fn created_share() -> MediaShareCreated {
        MediaShareCreated {
            share: share("share_2", "media_1", false),
            token: TOKEN_HEX.to_owned(),
            url: format!("/v1/media/share/{TOKEN_HEX}"),
        }
    }

    struct FakeState {
        list: Result<MediaPageData, ClientError>,
        folders: Result<Vec<MediaFolder>, ClientError>,
        tags: Result<Vec<MediaTag>, ClientError>,
        shares: Result<Vec<MediaShare>, ClientError>,
        properties: Result<MediaProperties, ClientError>,
        thumbnail: Result<Vec<u8>, ClientError>,
        download: Result<MediaContent, ClientError>,
        create_folder: Result<MediaFolder, ClientError>,
        update_folder: Result<MediaFolder, ClientError>,
        delete_folder: Result<MediaFolderDeleted, ClientError>,
        create_tag: Result<MediaTag, ClientError>,
        update_tag: Result<MediaTag, ClientError>,
        delete_tag: Result<(), ClientError>,
        set_tags: Result<Vec<MediaTag>, ClientError>,
        move_media: Result<MediaAsset, ClientError>,
        copy_media: Result<MediaAsset, ClientError>,
        create_share: Result<MediaShareCreated, ClientError>,
        revoke_share: Result<(), ClientError>,
        calls: Vec<&'static str>,
        last_query: Option<MediaQuery>,
        last_folder_create: Option<(String, Option<String>)>,
        last_folder_update: Option<(String, MediaFolderUpdate)>,
        last_folder_delete: Option<(String, bool)>,
        last_tag_update: Option<(String, Vec<String>, MediaTagMode)>,
        last_media_move: Option<(String, Option<String>)>,
        last_copy: Option<(String, Option<String>, MediaCopyConflict)>,
        last_share_ttl: Option<Option<u64>>,
        last_properties_id: Option<String>,
        last_download_id: Option<String>,
        last_thumbnail_id: Option<String>,
    }

    impl FakeState {
        fn new() -> Self {
            Self {
                list: Ok(MediaPageData::default()),
                folders: Ok(vec![
                    folder("folder_1", "Docs", None),
                    folder("folder_2", "Inbox", Some("folder_1")),
                ]),
                tags: Ok(vec![tag("tag_1", "work"), tag("tag_2", "urgent")]),
                shares: Ok(vec![share("share_1", "media_1", false)]),
                properties: Ok(properties()),
                thumbnail: Err(http(501, "not_implemented")),
                download: Ok(content(b"hello")),
                create_folder: Ok(folder("folder_new", "Project", Some("folder_1"))),
                update_folder: Ok(folder("folder_1", "Renamed", None)),
                delete_folder: Ok(MediaFolderDeleted {
                    deleted_media: 0,
                    cascade: false,
                }),
                create_tag: Ok(tag("tag_new", "new")),
                update_tag: Ok(tag("tag_1", "renamed")),
                delete_tag: Ok(()),
                set_tags: Ok(vec![tag("tag_1", "work"), tag("tag_2", "urgent")]),
                move_media: Ok(asset("media_1", "notes.txt", Some("folder_2"))),
                copy_media: Ok(asset("media_copy", "notes.txt", Some("folder_2"))),
                create_share: Ok(created_share()),
                revoke_share: Ok(()),
                calls: Vec::new(),
                last_query: None,
                last_folder_create: None,
                last_folder_update: None,
                last_folder_delete: None,
                last_tag_update: None,
                last_media_move: None,
                last_copy: None,
                last_share_ttl: None,
                last_properties_id: None,
                last_download_id: None,
                last_thumbnail_id: None,
            }
        }
    }

    struct FakeSource {
        state: Mutex<FakeState>,
    }

    impl FakeSource {
        fn new() -> Self {
            Self {
                state: Mutex::new(FakeState::new()),
            }
        }

        fn calls(&self) -> Vec<&'static str> {
            self.state.lock().expect("fake state").calls.clone()
        }

        fn set<F: FnOnce(&mut FakeState)>(&self, change: F) {
            change(&mut self.state.lock().expect("fake state"));
        }
    }

    impl MediaSource for FakeSource {
        fn list_media(
            &self,
            query: MediaQuery,
        ) -> MediaFuture<'_, Result<MediaPageData, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("list");
                let out = state.list.clone();
                state.last_query = Some(query);
                out
            })
        }

        fn get_media(&self, _id: String) -> MediaFuture<'_, Result<MediaAsset, ClientError>> {
            Box::pin(async move { Ok(asset("media_1", "notes.txt", None)) })
        }

        fn get_media_content(
            &self,
            _id: String,
        ) -> MediaFuture<'_, Result<MediaContent, ClientError>> {
            Box::pin(async move { Ok(content(b"hello")) })
        }

        fn upload_media(
            &self,
            _request: UploadMediaRequest,
        ) -> MediaFuture<'_, Result<MediaAsset, ClientError>> {
            Box::pin(async move { Ok(asset("media_new", "notes.txt", None)) })
        }

        fn delete_media(&self, _id: String) -> MediaFuture<'_, Result<(), ClientError>> {
            Box::pin(async move { Ok(()) })
        }

        fn list_folders(&self) -> MediaFuture<'_, Result<Vec<MediaFolder>, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("list_folders");
                state.folders.clone()
            })
        }

        fn create_folder(
            &self,
            name: String,
            parent_id: Option<String>,
        ) -> MediaFuture<'_, Result<MediaFolder, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("create_folder");
                state.last_folder_create = Some((name, parent_id));
                state.create_folder.clone()
            })
        }

        fn update_folder(
            &self,
            id: String,
            update: MediaFolderUpdate,
        ) -> MediaFuture<'_, Result<MediaFolder, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("update_folder");
                state.last_folder_update = Some((id, update));
                state.update_folder.clone()
            })
        }

        fn delete_folder(
            &self,
            id: String,
            cascade: bool,
        ) -> MediaFuture<'_, Result<MediaFolderDeleted, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("delete_folder");
                state.last_folder_delete = Some((id, cascade));
                state.delete_folder.clone()
            })
        }

        fn list_tags(&self) -> MediaFuture<'_, Result<Vec<MediaTag>, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("list_tags");
                state.tags.clone()
            })
        }

        fn create_tag(&self, _name: String) -> MediaFuture<'_, Result<MediaTag, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("create_tag");
                state.create_tag.clone()
            })
        }

        fn update_tag(
            &self,
            _id: String,
            _name: String,
        ) -> MediaFuture<'_, Result<MediaTag, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("update_tag");
                state.update_tag.clone()
            })
        }

        fn delete_tag(&self, _id: String) -> MediaFuture<'_, Result<(), ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("delete_tag");
                state.delete_tag.clone()
            })
        }

        fn set_media_tags(
            &self,
            id: String,
            tags: Vec<String>,
            mode: MediaTagMode,
        ) -> MediaFuture<'_, Result<Vec<MediaTag>, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("set_media_tags");
                state.last_tag_update = Some((id, tags, mode));
                state.set_tags.clone()
            })
        }

        fn get_media_properties(
            &self,
            id: String,
        ) -> MediaFuture<'_, Result<MediaProperties, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("properties");
                state.last_properties_id = Some(id);
                state.properties.clone()
            })
        }

        fn download_media(&self, id: String) -> MediaFuture<'_, Result<MediaContent, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("download");
                state.last_download_id = Some(id);
                state.download.clone()
            })
        }

        fn move_media(
            &self,
            id: String,
            folder_id: Option<String>,
        ) -> MediaFuture<'_, Result<MediaAsset, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("move_media");
                state.last_media_move = Some((id, folder_id));
                state.move_media.clone()
            })
        }

        fn copy_media(
            &self,
            id: String,
            folder_id: Option<String>,
            conflict: MediaCopyConflict,
        ) -> MediaFuture<'_, Result<MediaAsset, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("copy_media");
                state.last_copy = Some((id, folder_id, conflict));
                state.copy_media.clone()
            })
        }

        fn create_share(
            &self,
            _id: String,
            ttl_seconds: Option<u64>,
        ) -> MediaFuture<'_, Result<MediaShareCreated, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("create_share");
                state.last_share_ttl = Some(ttl_seconds);
                state.create_share.clone()
            })
        }

        fn list_shares(&self) -> MediaFuture<'_, Result<Vec<MediaShare>, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("list_shares");
                state.shares.clone()
            })
        }

        fn revoke_share(&self, _id: String) -> MediaFuture<'_, Result<(), ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("revoke_share");
                state.revoke_share.clone()
            })
        }

        fn get_media_thumbnail(&self, id: String) -> MediaFuture<'_, Result<Vec<u8>, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("thumbnail");
                state.last_thumbnail_id = Some(id);
                state.thumbnail.clone()
            })
        }
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        let mut future = pin!(future);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    fn run_pending(controller: &mut MediaController, source: &FakeSource) -> Option<MediaEvent> {
        let (epoch, pending) = controller.begin_action().expect("pending action");
        let result = block_on(execute_pending(source, pending))
            .map_err(|error| MediaError::from_client(&error));
        controller.apply_action(epoch, result)
    }

    fn load_folders(controller: &mut MediaController, source: &FakeSource) {
        let ticket = controller.begin_folders().expect("folders start");
        let result =
            block_on(source.list_folders()).map_err(|error| MediaError::from_client(&error));
        assert!(controller.apply_folders(ticket, result).is_none());
    }

    fn load_tags(controller: &mut MediaController, source: &FakeSource) {
        let ticket = controller.begin_tags().expect("tags start");
        let result = block_on(source.list_tags()).map_err(|error| MediaError::from_client(&error));
        assert!(controller.apply_tags(ticket, result).is_none());
    }

    fn load_shares(controller: &mut MediaController, source: &FakeSource) {
        let ticket = controller.begin_shares().expect("shares start");
        let result =
            block_on(source.list_shares()).map_err(|error| MediaError::from_client(&error));
        assert!(controller.apply_shares(ticket, result).is_none());
    }

    fn load_properties(
        controller: &mut MediaController,
        source: &FakeSource,
    ) -> Option<MediaEvent> {
        let ticket = controller
            .begin_properties("media_1")
            .expect("properties start");
        let result = block_on(source.get_media_properties("media_1".to_owned()))
            .map_err(|error| MediaError::from_client(&error));
        controller.apply_properties(ticket, "media_1", result)
    }

    fn language_page() -> MediaPage {
        MediaPage::with_source(
            Arc::new(FakeSource::new()),
            dsh_theme_for(ThemeName::ChironLight),
            Lang::EnUs,
        )
    }

    #[test]
    fn folders_are_listed_created_renamed_moved_and_deleted_with_real_counts() {
        let source = Arc::new(FakeSource::new());
        let mut controller = MediaController::new(source.clone());
        assert_eq!(controller.folders(), &LibraryLoad::Idle);
        load_folders(&mut controller, &source);
        assert_eq!(
            controller.folders(),
            &LibraryLoad::Ready(vec![
                folder("folder_1", "Docs", None),
                folder("folder_2", "Inbox", Some("folder_1")),
            ])
        );
        assert_eq!(
            controller.folder_label(Some("folder_2"), Lang::EnUs),
            "Docs / Inbox"
        );
        assert_eq!(controller.folder_label(None, Lang::EnUs), "Root");
        assert_eq!(controller.folder_label(Some("root"), Lang::EnUs), "Root");

        // Create: local validation rejects blank names, a valid name is trimmed and sent with
        // the chosen parent.
        assert!(!controller.request_create_folder("   ", None));
        assert_eq!(
            controller.form_problem(),
            Some(LibraryFormProblem::FolderNameEmpty)
        );
        assert!(
            controller.begin_action().is_none(),
            "nothing pending after invalid input"
        );
        assert!(controller.request_create_folder("  Project  ", Some("folder_1")));
        assert!(controller.form_problem().is_none());
        let (epoch, pending) = controller.begin_action().expect("create starts");
        assert_eq!(
            pending,
            PendingAction::CreateFolder {
                name: "Project".to_owned(),
                parent_id: Some("folder_1".to_owned()),
            }
        );
        assert_eq!(
            controller.action(),
            &LibraryActionPhase::Running(LibraryActionKind::CreateFolder)
        );
        assert!(
            controller.begin_action().is_none(),
            "writes are single-flight"
        );
        let result = block_on(execute_pending(source.as_ref(), pending))
            .map_err(|error| MediaError::from_client(&error));
        assert!(controller.apply_action(epoch, result).is_none());
        assert!(matches!(
            controller.action(),
            LibraryActionPhase::Done(LibraryOutcome::FolderCreated { folder }) if folder.id == "folder_new"
        ));
        assert_eq!(
            source.state.lock().expect("state").last_folder_create,
            Some(("Project".to_owned(), Some("folder_1".to_owned())))
        );
        assert!(
            matches!(controller.folders(), LibraryLoad::Ready(items) if items.iter().any(|f| f.id == "folder_new")),
            "the created folder is added to the local cache"
        );

        // Rename: the folder must be selected for edit first; blank names keep the edit open.
        let docs = folder("folder_1", "Docs", None);
        assert!(controller.begin_folder_rename(docs.clone()));
        assert_eq!(
            controller.folder_edit(),
            Some(&FolderEdit::Rename(docs.clone()))
        );
        assert!(!controller.request_rename_folder(" "));
        assert_eq!(
            controller.form_problem(),
            Some(LibraryFormProblem::FolderNameEmpty)
        );
        assert!(matches!(
            controller.folder_edit(),
            Some(FolderEdit::Rename(_))
        ));
        assert!(controller.request_rename_folder("Renamed"));
        assert!(controller.folder_edit().is_none());
        assert!(run_pending(&mut controller, &source).is_none());
        assert_eq!(
            source.state.lock().expect("state").last_folder_update,
            Some(("folder_1".to_owned(), MediaFolderUpdate::rename("Renamed")))
        );
        assert!(
            matches!(controller.folders(), LibraryLoad::Ready(items) if items.iter().any(|f| f.name == "Renamed")),
            "renamed folder replaces the cache entry"
        );

        // Move: choose a new parent through begin_folder_move + request_move_folder.
        let renamed = folder("folder_1", "Renamed", None);
        assert!(controller.begin_folder_move(renamed));
        assert!(
            !controller.request_rename_folder("Nope"),
            "rename is not active"
        );
        assert_eq!(
            controller.form_problem(),
            Some(LibraryFormProblem::NoEditTarget)
        );
        assert!(controller.begin_folder_move(folder("folder_1", "Renamed", None)));
        assert!(controller.request_move_folder(None));
        assert!(run_pending(&mut controller, &source).is_none());
        assert_eq!(
            source.state.lock().expect("state").last_folder_update,
            Some(("folder_1".to_owned(), MediaFolderUpdate::move_to(None)))
        );

        // Empty-folder delete: one confirmation, cascade=false.
        let docs = folder("folder_1", "Docs", None);
        assert!(controller.request_delete_folder(docs.clone(), false));
        assert_eq!(
            controller.confirm(),
            &LibraryConfirm::DeleteFolderEmpty {
                folder: docs.clone()
            }
        );
        assert!(
            controller.begin_action().is_none(),
            "confirmation is required first"
        );
        assert!(controller.cancel_confirm());
        assert_eq!(controller.confirm(), &LibraryConfirm::None);
        assert!(controller.request_delete_folder(docs.clone(), false));
        assert!(controller.confirm_current());
        assert_eq!(
            controller.pending(),
            Some(&PendingAction::DeleteFolder {
                folder: docs.clone(),
                cascade: false,
            })
        );
        assert!(run_pending(&mut controller, &source).is_none());
        assert_eq!(
            source.state.lock().expect("state").last_folder_delete,
            Some(("folder_1".to_owned(), false))
        );
        assert!(
            matches!(controller.folders(), LibraryLoad::Ready(items) if items.iter().all(|f| f.id != "folder_1")),
            "deleted folder is removed"
        );

        // Cascade delete: the first confirmation only advances to the final warning; nothing is
        // sent until the second confirmation. The real deleted count is kept in the outcome.
        let inbox = folder("folder_2", "Inbox", Some("folder_1"));
        assert!(controller.request_delete_folder(inbox.clone(), true));
        assert_eq!(
            controller.confirm(),
            &LibraryConfirm::DeleteFolderCascadeWarn {
                folder: inbox.clone()
            }
        );
        assert!(!controller.confirm_current(), "first step requires advance");
        assert!(controller.pending().is_none());
        assert!(
            controller.begin_action().is_none(),
            "no network before the final confirm"
        );
        assert!(controller.advance_cascade_confirm());
        assert_eq!(
            controller.confirm(),
            &LibraryConfirm::DeleteFolderCascadeFinal {
                folder: inbox.clone()
            }
        );
        assert!(controller.set_folder_filter(Some("folder_2")));
        source.set(|state| {
            state.delete_folder = Ok(MediaFolderDeleted {
                deleted_media: 7,
                cascade: true,
            });
        });
        let copies_before = source
            .calls()
            .iter()
            .filter(|call| **call == "delete_folder")
            .count();
        assert!(controller.confirm_current());
        assert!(run_pending(&mut controller, &source).is_none());
        let calls = source.calls();
        assert_eq!(
            calls
                .iter()
                .filter(|call| **call == "delete_folder")
                .count(),
            copies_before + 1,
            "exactly one cascade delete request"
        );
        assert_eq!(
            source.state.lock().expect("state").last_folder_delete,
            Some(("folder_2".to_owned(), true))
        );
        let outcome = match controller.action() {
            LibraryActionPhase::Done(outcome) => outcome.clone(),
            other => panic!("expected done cascade, got {other:?}"),
        };
        assert!(matches!(
            &outcome,
            LibraryOutcome::FolderDeleted { folder, deleted }
                if folder.id == "folder_2" && deleted.deleted_media == 7 && deleted.cascade
        ));
        assert_eq!(
            controller.folder_filter(),
            None,
            "a deleted folder can no longer be the active filter"
        );
        assert!(
            matches!(controller.folders(), LibraryLoad::Ready(items) if items.iter().all(|f| f.id != "folder_2"))
        );
        let page = language_page();
        for lang in Lang::ALL {
            let notice = page.outcome_text(*lang, &outcome);
            assert!(notice.contains('7'), "{lang:?}: {notice}");
            assert!(!notice.contains("sk-do-not-show"), "{notice}");
        }
        assert!(controller.dismiss_action());
        assert_eq!(controller.action(), &LibraryActionPhase::Idle);
    }

    #[test]
    fn tags_lifecycle_and_asset_tag_modes_update_real_caches() {
        let source = Arc::new(FakeSource::new());
        let mut controller = MediaController::new(source.clone());
        load_tags(&mut controller, &source);
        assert!(matches!(controller.tags(), LibraryLoad::Ready(items) if items.len() == 2));

        // Create.
        assert!(!controller.request_create_tag("   "));
        assert_eq!(
            controller.form_problem(),
            Some(LibraryFormProblem::TagNameEmpty)
        );
        assert!(controller.request_create_tag("  #New  "));
        let (_, pending) = controller.begin_action().expect("tag create");
        assert_eq!(
            pending,
            PendingAction::CreateTag {
                name: "#New".to_owned()
            },
            "the server normalizes the name"
        );
        let result = block_on(execute_pending(source.as_ref(), pending))
            .map_err(|error| MediaError::from_client(&error));
        assert!(controller.apply_action(1, result).is_none());
        assert!(source.calls().contains(&"create_tag"));
        assert!(
            matches!(controller.tags(), LibraryLoad::Ready(items) if items.iter().any(|t| t.id == "tag_new"))
        );
        assert!(controller.dismiss_action());

        // Rename.
        let work = tag("tag_1", "work");
        assert!(controller.begin_tag_rename(work.clone()));
        assert_eq!(controller.tag_edit(), Some(&TagEdit::Rename(work.clone())));
        assert!(controller.request_rename_tag("  Renamed  "));
        assert!(controller.tag_edit().is_none());
        assert!(run_pending(&mut controller, &source).is_none());
        assert!(source.calls().contains(&"update_tag"));
        assert!(
            matches!(controller.tags(), LibraryLoad::Ready(items) if items.iter().any(|t| t.name == "renamed")),
            "renamed tag replaces the cache entry"
        );
        assert!(controller.dismiss_action());

        // Asset tag add / remove / set, driven by the selected asset and its properties.
        assert!(controller.select_media(asset("media_1", "notes.txt", None)));
        assert!(load_properties(&mut controller, &source).is_none());
        source.set(|state| {
            state.set_tags = Ok(vec![tag("tag_1", "work"), tag("tag_2", "urgent")]);
        });
        assert!(controller.request_set_selected_tags(vec![" Work ".to_owned()], MediaTagMode::Add));
        let (add_epoch, pending) = controller.begin_action().expect("add tags");
        assert_eq!(
            pending,
            PendingAction::SetMediaTags {
                media_id: "media_1".to_owned(),
                tags: vec!["Work".to_owned()],
                mode: MediaTagMode::Add,
            }
        );
        assert_eq!(
            controller.action(),
            &LibraryActionPhase::Running(LibraryActionKind::SetTags)
        );
        let result = block_on(execute_pending(source.as_ref(), pending))
            .map_err(|error| MediaError::from_client(&error));
        assert!(controller.apply_action(add_epoch, result).is_none());
        assert_eq!(
            source.state.lock().expect("state").last_tag_update,
            Some((
                "media_1".to_owned(),
                vec!["Work".to_owned()],
                MediaTagMode::Add
            ))
        );
        assert!(
            matches!(controller.properties(), PropertiesPhase::Ready(props) if props.tags.len() == 2),
            "properties reflect the server's returned tag list"
        );
        assert!(controller.dismiss_action());

        source.set(|state| state.set_tags = Ok(vec![tag("tag_2", "urgent")]));
        assert!(
            controller.request_set_selected_tags(vec!["work".to_owned()], MediaTagMode::Remove)
        );
        assert_eq!(
            controller.pending().map(PendingAction::kind),
            Some(LibraryActionKind::RemoveTag)
        );
        assert!(run_pending(&mut controller, &source).is_none());
        assert!(matches!(
            controller.properties(),
            PropertiesPhase::Ready(props) if props.tags == vec![tag("tag_2", "urgent")]
        ));
        assert!(controller.dismiss_action());

        assert!(
            !controller.request_set_selected_tags(Vec::new(), MediaTagMode::Add),
            "adding nothing is rejected"
        );
        assert_eq!(
            controller.form_problem(),
            Some(LibraryFormProblem::TagsEmpty)
        );
        assert!(
            controller.request_set_selected_tags(Vec::new(), MediaTagMode::Set),
            "an empty set clears all tags"
        );
        assert!(matches!(
            controller.pending(),
            Some(PendingAction::SetMediaTags { tags, mode: MediaTagMode::Set, .. }) if tags.is_empty()
        ));
        assert!(
            controller.request_set_selected_tags(vec!["work".to_owned()], MediaTagMode::Remove)
        );
        assert!(run_pending(&mut controller, &source).is_none());
        assert!(controller.dismiss_action());

        // Delete tag: confirmation required; tag filter and properties are cleaned locally.
        assert!(controller.set_tag_filter(Some("renamed")));
        assert!(controller.request_delete_tag(tag("tag_1", "renamed")));
        assert_eq!(
            controller.confirm(),
            &LibraryConfirm::DeleteTag {
                tag: tag("tag_1", "renamed")
            }
        );
        assert!(controller.begin_action().is_none());
        assert!(controller.confirm_current());
        assert!(run_pending(&mut controller, &source).is_none());
        assert!(source.calls().contains(&"delete_tag"));
        assert!(
            matches!(controller.tags(), LibraryLoad::Ready(items) if items.iter().all(|t| t.id != "tag_1"))
        );
        assert_eq!(
            controller.tag_filter(),
            None,
            "deleted tag filter is cleared"
        );

        // No selection: asset tag updates are refused locally with the real reason.
        controller.clear_selection();
        assert!(!controller.request_set_selected_tags(vec!["work".to_owned()], MediaTagMode::Add));
        assert_eq!(
            controller.form_problem(),
            Some(LibraryFormProblem::NoSelection)
        );
    }

    #[test]
    fn filters_combine_in_the_real_query_and_refresh_uses_them() {
        let source = Arc::new(FakeSource::new());
        let mut controller = MediaController::new(source.clone());
        load_folders(&mut controller, &source);
        assert!(controller.set_filter(Some("image/png")));
        assert!(controller.set_folder_filter(Some("folder_2")));
        assert!(controller.set_tag_filter(Some("work")));
        assert!(controller.request_search("  hello world  "));
        assert_eq!(
            controller.query(20),
            MediaQuery {
                limit: 20,
                offset: 20,
                media_type: Some("image/png".to_owned()),
                folder_id: Some("folder_2".to_owned()),
                tag: Some("work".to_owned()),
                query: Some("hello world".to_owned()),
            }
        );
        assert_eq!(
            controller.upload_folder().as_deref(),
            Some("folder_2"),
            "uploads go into the concrete folder currently being viewed"
        );
        assert!(
            controller
                .upload_folder_notice(Lang::EnUs)
                .contains("Docs / Inbox")
        );
        let request = UploadMediaRequest::from_bytes("note.txt", "text/plain", b"hello")
            .with_folder(controller.upload_folder().as_deref());
        assert_eq!(request.folder_id.as_deref(), Some("folder_2"));

        // The refresh really asks the source with those filters and the reported page replaces
        // the list.
        source.set(|state| {
            state.list = Ok(MediaPageData {
                items: Vec::new(),
                total: 0,
                limit: 20,
                offset: 0,
            });
        });
        let ticket = controller.begin_refresh().expect("refresh starts");
        let query = controller.query(0);
        let result =
            block_on(source.list_media(query)).map_err(|error| MediaError::from_client(&error));
        assert!(controller.apply_refresh(ticket, result).is_none());
        assert_eq!(
            source.state.lock().expect("state").last_query,
            Some(controller.query(0))
        );

        // Over-long search is rejected locally and keeps the previous keyword.
        let too_long = "x".repeat(201);
        assert!(!controller.request_search(&too_long));
        assert_eq!(
            controller.form_problem(),
            Some(LibraryFormProblem::SearchTooLong)
        );
        assert_eq!(controller.search_query(), Some("hello world"));

        // Root / all filters never become an upload folder.
        assert!(controller.set_folder_filter(Some("root")));
        assert_eq!(controller.upload_folder(), None);
        assert!(controller.upload_folder_notice(Lang::EnUs).contains("Root"));
        assert!(controller.set_folder_filter(Some("unfiled")));
        assert_eq!(controller.upload_folder(), None);
        assert!(controller.set_folder_filter(Some("folder_2")));

        assert!(controller.clear_filters());
        assert_eq!(controller.filter(), None);
        assert_eq!(controller.folder_filter(), None);
        assert_eq!(controller.tag_filter(), None);
        assert_eq!(controller.search_query(), None);
        assert_eq!(controller.query(0), MediaQuery::new());
    }

    #[test]
    fn move_and_copy_conflicts_require_explicit_overwrite_confirmation() {
        let source = Arc::new(FakeSource::new());
        let mut controller = MediaController::new(source.clone());
        source.set(|state| {
            state.list = Ok(MediaPageData {
                items: vec![asset("media_1", "notes.txt", Some("folder_1"))],
                total: 1,
                limit: 20,
                offset: 0,
            });
        });
        let ticket = controller.begin_refresh().expect("list");
        let result = block_on(source.list_media(controller.query(0)))
            .map_err(|e| MediaError::from_client(&e));
        assert!(controller.apply_refresh(ticket, result).is_none());
        assert!(controller.select_media(asset("media_1", "notes.txt", Some("folder_1"))));
        assert!(load_properties(&mut controller, &source).is_none());
        // Properties are authoritative and move the selection to the folder the server
        // reports (`folder_2`); reselect the original folder_1 asset so the move below
        // exercises a real folder change.
        assert!(controller.select_media(asset("media_1", "notes.txt", Some("folder_1"))));

        // Move.
        assert!(controller.request_move_selected(Some("folder_2")));
        assert_eq!(
            controller.pending(),
            Some(&PendingAction::MoveMedia {
                media: asset("media_1", "notes.txt", Some("folder_1")),
                folder_id: Some("folder_2".to_owned()),
            })
        );
        assert!(run_pending(&mut controller, &source).is_none());
        assert_eq!(
            source.state.lock().expect("state").last_media_move,
            Some(("media_1".to_owned(), Some("folder_2".to_owned())))
        );
        assert!(matches!(
            controller.action(),
            LibraryActionPhase::Done(LibraryOutcome::MediaMoved { asset }) if asset.folder_id.as_deref() == Some("folder_2")
        ));
        assert_eq!(
            controller.selected().map(|a| a.folder_id.as_deref()),
            Some(Some("folder_2")),
            "the selected asset follows the server's returned folderId"
        );
        assert_eq!(
            controller.items()[0].folder_id.as_deref(),
            Some("folder_2"),
            "the list row is updated with the real returned metadata"
        );
        let page = language_page();
        let outcome = match controller.action() {
            LibraryActionPhase::Done(outcome) => outcome.clone(),
            other => panic!("expected done move, got {other:?}"),
        };
        for lang in Lang::ALL {
            let notice = page.outcome_text(*lang, &outcome);
            assert!(notice.contains("notes.txt"), "{lang:?}: {notice}");
        }
        assert!(controller.dismiss_action());

        // Copy with rename (default): no confirmation needed.
        source.set(|state| {
            state.copy_media = Ok(asset("media_copy", "notes.txt", Some("folder_1")));
        });
        assert_eq!(controller.copy_conflict(), MediaCopyConflict::Rename);
        assert!(!controller.set_copy_conflict(MediaCopyConflict::Rename));
        assert!(controller.request_copy_selected(Some("folder_1"), MediaCopyConflict::Rename));
        assert!(controller.confirm() == &LibraryConfirm::None);
        assert!(run_pending(&mut controller, &source).is_none());
        assert_eq!(
            source.state.lock().expect("state").last_copy,
            Some((
                "media_1".to_owned(),
                Some("folder_1".to_owned()),
                MediaCopyConflict::Rename
            ))
        );
        assert!(matches!(
            controller.action(),
            LibraryActionPhase::Done(LibraryOutcome::MediaCopied { asset, conflict })
                if asset.id == "media_copy" && *conflict == MediaCopyConflict::Rename
        ));
        assert!(controller.dismiss_action());

        // Copy with fail: a real 409 is shown as a conflict, not a success.
        source.set(|state| state.copy_media = Err(http(409, "conflict")));
        assert!(controller.set_copy_conflict(MediaCopyConflict::Fail));
        assert!(controller.request_copy_selected(None, MediaCopyConflict::Fail));
        assert!(run_pending(&mut controller, &source).is_none());
        assert!(matches!(
            controller.action(),
            LibraryActionPhase::Failed { kind: LibraryActionKind::CopyMedia, error }
                if error.kind == MediaErrorKind::Conflict && error.status == Some(409)
        ));
        for lang in Lang::ALL {
            let notice = super::super::error_text(*lang, &mapped(409, "conflict"));
            assert!(notice.contains("409"), "{lang:?}: {notice}");
            assert!(!notice.contains("sk-do-not-show"), "{notice}");
        }
        assert!(controller.dismiss_action());

        // Copy with overwrite: nothing is sent until the destructive overwrite is confirmed.
        assert!(controller.set_copy_conflict(MediaCopyConflict::Overwrite));
        let copies_before = source
            .calls()
            .iter()
            .filter(|call| **call == "copy_media")
            .count();
        assert!(controller.request_copy_selected(Some("folder_2"), MediaCopyConflict::Overwrite));
        assert!(
            controller.pending().is_none(),
            "overwrite must wait for confirmation"
        );
        assert!(matches!(
            controller.confirm(),
            LibraryConfirm::OverwriteCopy { media, folder_id }
                if media.id == "media_1" && folder_id.as_deref() == Some("folder_2")
        ));
        assert!(
            controller.begin_action().is_none(),
            "no request before confirmation"
        );
        assert_eq!(
            source
                .calls()
                .iter()
                .filter(|call| **call == "copy_media")
                .count(),
            copies_before
        );
        assert!(controller.confirm_current());
        assert_eq!(
            controller.pending(),
            Some(&PendingAction::CopyMedia {
                media: asset("media_1", "notes.txt", Some("folder_2")),
                folder_id: Some("folder_2".to_owned()),
                conflict: MediaCopyConflict::Overwrite,
            })
        );
        source.set(|state| {
            state.copy_media = Ok(asset("media_overwrite", "notes.txt", Some("folder_2")));
        });
        assert!(run_pending(&mut controller, &source).is_none());
        assert_eq!(
            source.state.lock().expect("state").last_copy,
            Some((
                "media_1".to_owned(),
                Some("folder_2".to_owned()),
                MediaCopyConflict::Overwrite
            ))
        );
        assert!(matches!(
            controller.action(),
            LibraryActionPhase::Done(LibraryOutcome::MediaCopied { asset, .. }) if asset.id == "media_overwrite"
        ));
        assert!(controller.dismiss_action());

        // No selection: refused locally.
        controller.clear_selection();
        assert!(!controller.request_move_selected(None));
        assert_eq!(
            controller.form_problem(),
            Some(LibraryFormProblem::NoSelection)
        );
        assert!(!controller.request_copy_selected(None, MediaCopyConflict::Fail));
    }

    #[test]
    fn properties_panel_shows_real_metadata_and_maps_failures() {
        let source = Arc::new(FakeSource::new());
        let mut controller = MediaController::new(source.clone());
        assert!(controller.select_media(asset("media_1", "old-name.txt", None)));
        assert_eq!(controller.properties(), &PropertiesPhase::Closed);
        assert!(load_properties(&mut controller, &source).is_none());
        assert_eq!(
            source
                .state
                .lock()
                .expect("state")
                .last_properties_id
                .as_deref(),
            Some("media_1")
        );
        let PropertiesPhase::Ready(props) = controller.properties() else {
            panic!("expected properties");
        };
        assert_eq!(props.filename, "notes.txt");
        assert_eq!(props.mime, "text/plain");
        assert_eq!(props.media_type, "text/plain");
        assert_eq!(props.size, 5);
        assert_eq!(props.sha256, SHA);
        assert_eq!(props.folder_id.as_deref(), Some("folder_2"));
        assert_eq!(
            props.folder_path,
            vec!["Docs".to_owned(), "Inbox".to_owned()]
        );
        assert_eq!(
            props.tags,
            vec![tag("tag_1", "work"), tag("tag_2", "urgent")]
        );
        assert_eq!(props.created_at, T0);
        assert_eq!(
            controller.selected().map(|a| a.folder_id.as_deref()),
            Some(Some("folder_2")),
            "properties update the selected asset from the server"
        );
        // An id mismatch is an invalid response, never shown as attributes of another asset.
        let ticket = controller.begin_properties("media_1").expect("reload");
        let mut wrong = properties();
        wrong.id = "media_other".to_owned();
        assert!(
            controller
                .apply_properties(ticket, "media_1", Ok(wrong))
                .is_none()
        );
        assert!(matches!(
            controller.properties(),
            PropertiesPhase::Failed { id, error }
                if id == "media_1" && error.kind == MediaErrorKind::InvalidResponse
        ));

        // Real 404 / 403 / 401 mapping.
        let ticket = controller.begin_properties("media_1").expect("reload");
        assert!(
            controller
                .apply_properties(ticket, "media_1", Err(mapped(404, "not_found")))
                .is_none()
        );
        assert!(matches!(
            controller.properties(),
            PropertiesPhase::Failed { error, .. }
                if error.kind == MediaErrorKind::NotFound && error.status == Some(404)
        ));
        let ticket = controller.begin_properties("media_1").expect("reload");
        let error = mapped(401, "unauthorized");
        assert_eq!(
            controller.apply_properties(ticket, "media_1", Err(error)),
            Some(MediaEvent::Unauthenticated)
        );
        assert!(matches!(
            controller.properties(),
            PropertiesPhase::Failed { error, .. } if error.is_unauthenticated()
        ));
    }

    #[test]
    fn share_token_is_shown_once_and_can_be_revoked() {
        let source = Arc::new(FakeSource::new());
        let mut controller = MediaController::new(source.clone());
        load_shares(&mut controller, &source);
        assert!(matches!(controller.shares(), LibraryLoad::Ready(items) if items.len() == 1));
        assert!(controller.share_created().is_none());
        assert!(!controller.dismiss_share_created());

        // TTL choices are bounded by the store's real limits.
        assert_eq!(controller.share_ttl_seconds(), 604_800);
        assert!(controller.set_share_ttl(3_600));
        assert_eq!(controller.share_ttl_seconds(), 3_600);
        assert!(!controller.set_share_ttl(59));
        assert!(!controller.set_share_ttl(2_592_001));
        assert!(!controller.set_share_ttl(3_600), "unchanged TTL");
        assert_eq!(controller.share_ttl_seconds(), 3_600);

        assert!(!controller.request_create_share(), "no selected asset");
        assert_eq!(
            controller.form_problem(),
            Some(LibraryFormProblem::NoSelection)
        );
        assert!(controller.select_media(asset("media_1", "notes.txt", Some("folder_2"))));
        assert!(controller.request_create_share());
        assert_eq!(
            controller.pending(),
            Some(&PendingAction::CreateShare {
                media: asset("media_1", "notes.txt", Some("folder_2")),
                ttl_seconds: Some(3_600),
            })
        );
        assert!(run_pending(&mut controller, &source).is_none());
        assert_eq!(
            source.state.lock().expect("state").last_share_ttl,
            Some(Some(3_600)),
            "the chosen TTL reaches the real create_share call"
        );
        let created = created_share();
        assert_eq!(controller.share_created(), Some(&created));
        assert_eq!(created.token.len(), 64);
        assert_eq!(created.url, format!("/v1/media/share/{}", created.token));
        assert!(matches!(
            controller.action(),
            LibraryActionPhase::Done(LibraryOutcome::ShareCreated { created: value }) if *value == created
        ));
        assert!(
            controller
                .shares()
                .ready()
                .is_some_and(|items| items.iter().all(|s| s.id != "share_2")),
            "the token response is not merged into the list metadata"
        );
        let page = language_page();
        let outcome = match controller.action() {
            LibraryActionPhase::Done(outcome) => outcome.clone(),
            other => panic!("expected done share, got {other:?}"),
        };
        for lang in Lang::ALL {
            let notice = page.outcome_text(*lang, &outcome);
            assert!(notice.contains("share_2"), "{lang:?}: {notice}");
        }
        let serialized = serde_json::to_string(controller.shares().ready().expect("shares"))
            .expect("serialize list");
        assert!(!serialized.contains(&created.token), "{serialized}");

        // Dismissing removes the plaintext for good.
        assert!(controller.dismiss_share_created());
        assert!(controller.share_created().is_none());
        assert!(!controller.dismiss_share_created());
        assert!(controller.dismiss_action());

        // Creating another share works and can be revoked; revocation clears the one-time token
        // only when it belongs to that share.
        load_shares(&mut controller, &source);
        assert!(controller.request_create_share());
        assert!(run_pending(&mut controller, &source).is_none());
        assert!(controller.share_created().is_some());
        assert!(controller.request_revoke_share(share("share_2", "media_1", false)));
        assert_eq!(
            controller.pending(),
            Some(&PendingAction::RevokeShare {
                share: share("share_2", "media_1", false),
            })
        );
        assert!(run_pending(&mut controller, &source).is_none());
        assert!(source.calls().contains(&"revoke_share"));
        assert!(
            controller.share_created().is_none(),
            "revoked share token is dropped"
        );
        assert!(matches!(
            controller.action(),
            LibraryActionPhase::Done(LibraryOutcome::ShareRevoked { share_id }) if share_id == "share_2"
        ));
        assert!(
            controller
                .shares()
                .ready()
                .is_some_and(|items| items.iter().all(|s| s.id != "share_2"))
        );
        assert!(controller.dismiss_action());

        // A fresh share, then a 401 while revoking: the host event fires and the token stays
        // only because the revoke did not succeed.
        assert!(controller.request_create_share());
        assert!(run_pending(&mut controller, &source).is_none());
        assert!(controller.share_created().is_some());
        source.set(|state| state.revoke_share = Err(http(401, "unauthorized")));
        assert!(controller.request_revoke_share(share("share_2", "media_1", false)));
        assert_eq!(
            run_pending(&mut controller, &source),
            Some(MediaEvent::Unauthenticated)
        );
        assert!(matches!(
            controller.action(),
            LibraryActionPhase::Failed { kind: LibraryActionKind::RevokeShare, error }
                if error.is_unauthenticated()
        ));
        assert!(
            controller.share_created().is_some(),
            "a failed revoke does not pretend the share was revoked"
        );
    }

    #[test]
    fn download_returns_real_bytes_and_export_never_fakes_a_save() {
        let source = Arc::new(FakeSource::new());
        let mut controller = MediaController::new(source.clone());
        assert!(controller.select_media(asset("media_1", "notes.txt", Some("folder_2"))));
        let ticket = controller
            .begin_download("media_1")
            .expect("download starts");
        assert_eq!(
            controller.download(),
            &DownloadPhase::Loading("media_1".to_owned())
        );
        assert!(
            controller.begin_download("media_1").is_none(),
            "single-flight download"
        );
        let result = block_on(source.download_media("media_1".to_owned()))
            .map_err(|error| MediaError::from_client(&error));
        assert!(
            controller
                .apply_download(ticket, "media_1", result)
                .is_none()
        );
        assert_eq!(
            source
                .state
                .lock()
                .expect("state")
                .last_download_id
                .as_deref(),
            Some("media_1")
        );
        let DownloadPhase::Ready(download) = controller.download() else {
            panic!("expected downloaded bytes");
        };
        assert_eq!(
            download,
            &DownloadedMedia {
                asset: asset("media_1", "notes.txt", Some("folder_2")),
                content: content(b"hello"),
            }
        );
        assert_eq!(download.text(), Some("hello"));
        assert_eq!(download.base64(), "aGVsbG8=");
        assert_eq!(download.data_url(), "data:text/plain;base64,aGVsbG8=");
        assert!(download.content.data == b"hello");
        assert_eq!(base64_encode(b"ab"), "YWI=");
        assert_eq!(base64_encode(&[]), "");
        for lang in Lang::ALL {
            let hint = library_text(*lang, LT::DownloadNativeHint);
            assert!(!hint.trim().is_empty());
            assert!(!hint.contains("sk-do-not-show"));
            assert!(!library_text(*lang, LT::DownloadWebHint).trim().is_empty());
        }
        assert!(library_text(Lang::EnUs, LT::DownloadNativeHint).contains("never claims"));

        // Size / type / digest must agree with the known metadata before bytes are offered.
        source.set(|state| state.download = Ok(content(b"longer")));
        let ticket = controller.begin_download("media_1").expect("retry");
        let result = block_on(source.download_media("media_1".to_owned()))
            .map_err(|error| MediaError::from_client(&error));
        assert!(
            controller
                .apply_download(ticket, "media_1", result)
                .is_none()
        );
        assert!(matches!(
            controller.download(),
            DownloadPhase::Failed { error, .. } if error.kind == MediaErrorKind::InvalidResponse
        ));

        // A binary asset is not offered as text.
        let binary = DownloadedMedia {
            asset: MediaAsset {
                media_type: "image/png".to_owned(),
                ..asset("media_2", "pixel.png", None)
            },
            content: MediaContent {
                id: "media_2".to_owned(),
                media_type: "image/png".to_owned(),
                size: 2,
                sha256: SHA.to_owned(),
                data: vec![0x89, b'P'],
            },
        };
        assert_eq!(binary.text(), None);
        assert_eq!(binary.base64(), "iVA=");

        // 404 and 401 are real failures.
        source.set(|state| state.download = Err(http(404, "not_found")));
        let ticket = controller.begin_download("media_1").expect("retry");
        let result = block_on(source.download_media("media_1".to_owned()))
            .map_err(|error| MediaError::from_client(&error));
        assert!(
            controller
                .apply_download(ticket, "media_1", result)
                .is_none()
        );
        assert!(matches!(
            controller.download(),
            DownloadPhase::Failed { error, .. }
                if error.kind == MediaErrorKind::NotFound && error.status == Some(404)
        ));
        source.set(|state| state.download = Err(http(401, "unauthorized")));
        let ticket = controller.begin_download("media_1").expect("retry");
        let result = block_on(source.download_media("media_1".to_owned()))
            .map_err(|error| MediaError::from_client(&error));
        assert_eq!(
            controller.apply_download(ticket, "media_1", result),
            Some(MediaEvent::Unauthenticated)
        );
    }

    #[test]
    fn thumbnail_501_is_explicitly_unsupported_and_real_bytes_are_never_faked() {
        let source = Arc::new(FakeSource::new());
        let mut controller = MediaController::new(source.clone());
        let ticket = controller
            .begin_thumbnail("media_1")
            .expect("thumbnail starts");
        assert_eq!(
            controller.thumbnail(),
            &ThumbnailPhase::Loading("media_1".to_owned())
        );
        assert!(
            controller.begin_thumbnail("media_1").is_none(),
            "single-flight"
        );
        let result = block_on(source.get_media_thumbnail("media_1".to_owned()))
            .map_err(|error| MediaError::from_client(&error));
        assert!(
            controller
                .apply_thumbnail(ticket, "media_1", result)
                .is_none()
        );
        assert_eq!(
            controller.thumbnail(),
            &ThumbnailPhase::Unsupported("media_1".to_owned()),
            "HTTP 501 maps to an explicit unsupported state"
        );
        assert_eq!(
            source
                .state
                .lock()
                .expect("state")
                .last_thumbnail_id
                .as_deref(),
            Some("media_1")
        );
        for lang in Lang::ALL {
            let notice = library_text(*lang, LT::ThumbnailUnsupported);
            assert!(notice.contains("501"), "{lang:?}: {notice}");
        }

        // A future gateway may return real bytes; they are kept verbatim for rendering.
        source.set(|state| state.thumbnail = Ok(vec![0x89, b'P', b'N', b'G']));
        let ticket = controller.begin_thumbnail("media_1").expect("retry");
        let result = block_on(source.get_media_thumbnail("media_1".to_owned()))
            .map_err(|error| MediaError::from_client(&error));
        assert!(
            controller
                .apply_thumbnail(ticket, "media_1", result)
                .is_none()
        );
        assert_eq!(
            controller.thumbnail(),
            &ThumbnailPhase::Ready {
                id: "media_1".to_owned(),
                bytes: vec![0x89, b'P', b'N', b'G'],
            }
        );

        // Empty bytes are an invalid response, never an image placeholder.
        source.set(|state| state.thumbnail = Ok(Vec::new()));
        let ticket = controller.begin_thumbnail("media_1").expect("retry");
        let result = block_on(source.get_media_thumbnail("media_1".to_owned()))
            .map_err(|error| MediaError::from_client(&error));
        assert!(
            controller
                .apply_thumbnail(ticket, "media_1", result)
                .is_none()
        );
        assert!(matches!(
            controller.thumbnail(),
            ThumbnailPhase::Failed { error, .. } if error.kind == MediaErrorKind::InvalidResponse
        ));

        // 404 / 401.
        source.set(|state| state.thumbnail = Err(http(404, "not_found")));
        let ticket = controller.begin_thumbnail("media_1").expect("retry");
        let result = block_on(source.get_media_thumbnail("media_1".to_owned()))
            .map_err(|error| MediaError::from_client(&error));
        assert!(
            controller
                .apply_thumbnail(ticket, "media_1", result)
                .is_none()
        );
        assert!(matches!(
            controller.thumbnail(),
            ThumbnailPhase::Failed { error, .. } if error.kind == MediaErrorKind::NotFound
        ));
        source.set(|state| state.thumbnail = Err(http(401, "unauthorized")));
        let ticket = controller.begin_thumbnail("media_1").expect("retry");
        let result = block_on(source.get_media_thumbnail("media_1".to_owned()))
            .map_err(|error| MediaError::from_client(&error));
        assert_eq!(
            controller.apply_thumbnail(ticket, "media_1", result),
            Some(MediaEvent::Unauthenticated)
        );
    }

    #[test]
    fn every_library_read_and_write_propagates_401_and_ignores_stale_results() {
        let source = Arc::new(FakeSource::new());
        let mut controller = MediaController::new(source.clone());
        let unauthorized = mapped(401, "unauthorized");

        // Reads: stale epoch first, then a 401 produces the host event.
        let ticket = controller.begin_folders().expect("folders");
        assert_eq!(
            controller.apply_folders(ticket, Err(unauthorized.clone())),
            Some(MediaEvent::Unauthenticated)
        );
        assert!(
            matches!(controller.folders(), LibraryLoad::Failed(error) if error.is_unauthenticated())
        );
        assert!(
            controller
                .apply_folders(ticket, Err(unauthorized.clone()))
                .is_none(),
            "stale result ignored"
        );

        let ticket = controller.begin_tags().expect("tags");
        assert_eq!(
            controller.apply_tags(ticket, Err(unauthorized.clone())),
            Some(MediaEvent::Unauthenticated)
        );
        assert!(
            matches!(controller.tags(), LibraryLoad::Failed(error) if error.is_unauthenticated())
        );

        let ticket = controller.begin_shares().expect("shares");
        assert_eq!(
            controller.apply_shares(ticket, Err(unauthorized.clone())),
            Some(MediaEvent::Unauthenticated)
        );
        assert!(
            matches!(controller.shares(), LibraryLoad::Failed(error) if error.is_unauthenticated())
        );
        assert!(
            controller.apply_shares(ticket, Ok(vec![])).is_none(),
            "stale result ignored"
        );
        assert!(matches!(controller.shares(), LibraryLoad::Failed(_)));

        let ticket = controller.begin_properties("media_1").expect("properties");
        assert_eq!(
            controller.apply_properties(ticket, "media_1", Err(unauthorized.clone())),
            Some(MediaEvent::Unauthenticated)
        );
        let ticket = controller.begin_download("media_1").expect("download");
        assert_eq!(
            controller.apply_download(ticket, "media_1", Err(unauthorized.clone())),
            Some(MediaEvent::Unauthenticated)
        );
        let ticket = controller.begin_thumbnail("media_1").expect("thumbnail");
        assert_eq!(
            controller.apply_thumbnail(ticket, "media_1", Err(unauthorized.clone())),
            Some(MediaEvent::Unauthenticated)
        );

        // Write: 401 → event + Failed, and the write itself is single-flight.
        assert!(controller.select_media(asset("media_1", "notes.txt", None)));
        assert!(controller.request_create_share());
        let (epoch, _pending) = controller.begin_action().expect("share pending");
        assert_eq!(
            controller.apply_action(epoch, Err(unauthorized.clone())),
            Some(MediaEvent::Unauthenticated)
        );
        assert!(matches!(
            controller.action(),
            LibraryActionPhase::Failed { kind: LibraryActionKind::CreateShare, error }
                if error.is_unauthenticated()
        ));
        assert!(controller.share_created().is_none());
        assert!(
            controller
                .apply_action(
                    epoch + 1,
                    Ok(LibraryOutcome::MediaCopied {
                        asset: asset("x", "x.txt", None),
                        conflict: MediaCopyConflict::Rename
                    })
                )
                .is_none()
        );

        // Other error classes survive as kinds + statuses without server text.
        for (status, code, kind) in [
            (400, "bad_request", MediaErrorKind::BadRequest),
            (403, "forbidden", MediaErrorKind::Forbidden),
            (404, "not_found", MediaErrorKind::NotFound),
            (409, "conflict", MediaErrorKind::Conflict),
            (413, "payload_too_large", MediaErrorKind::PayloadTooLarge),
            (501, "not_implemented", MediaErrorKind::NotImplemented),
            (503, "service_unavailable", MediaErrorKind::Server),
        ] {
            let error = mapped(status, code);
            assert_eq!(error.kind, kind, "{status}");
            assert_eq!(error.status, Some(status));
            for lang in Lang::ALL {
                let notice = super::super::error_text(*lang, &error);
                assert!(
                    notice.contains(&format!("(HTTP {status})")),
                    "{lang:?}: {notice}"
                );
                assert!(!notice.contains("sk-do-not-show"), "{notice}");
                assert!(!notice.contains("/srv/private-root"), "{notice}");
            }
        }
    }

    #[test]
    fn all_library_text_and_problem_texts_are_non_empty_in_three_languages() {
        for key in LT::ALL {
            for lang in Lang::ALL {
                let value = library_text(*lang, *key);
                assert!(
                    !value.trim().is_empty() && value != "—",
                    "{key:?} is missing text for {lang:?}"
                );
            }
        }
        for problem in [
            LibraryFormProblem::FolderNameEmpty,
            LibraryFormProblem::FolderNameTooLong,
            LibraryFormProblem::TagNameEmpty,
            LibraryFormProblem::TagNameTooLong,
            LibraryFormProblem::SearchTooLong,
            LibraryFormProblem::TagsEmpty,
            LibraryFormProblem::NoSelection,
            LibraryFormProblem::NoEditTarget,
        ] {
            for lang in Lang::ALL {
                assert!(!library_problem_text(*lang, problem).trim().is_empty());
            }
        }
        // The count-bearing strings really interpolate.
        assert!(library_text(Lang::ZhCn, LT::FolderDeleted).contains("{name}"));
        assert!(library_text(Lang::ZhCn, LT::FolderDeleted).contains("{deleted}"));
    }
}

/// 当前资产的属性加载阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PropertiesPhase {
    /// 未请求（或没有选中资产）。
    Closed,
    /// 正在读取该资产属性。
    Loading(String),
    /// 已取得真实属性。
    Ready(MediaProperties),
    /// 读取失败。
    Failed {
        /// 目标资产 id。
        id: String,
        /// 错误分类。
        error: MediaError,
    },
}

/// 缩略图请求阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThumbnailPhase {
    /// 未请求。
    Idle,
    /// 正在请求该资产缩略图。
    Loading(String),
    /// 服务端返回了真实字节。
    Ready {
        /// 资产 id。
        id: String,
        /// 服务端返回的真实字节（不伪造）。
        bytes: Vec<u8>,
    },
    /// 服务端明确返回 501：当前构建不支持缩略图。
    Unsupported(String),
    /// 其他错误。
    Failed {
        /// 目标资产 id。
        id: String,
        /// 错误分类。
        error: MediaError,
    },
}

/// 已下载的真实内容：资产元数据 + 解码后的真实字节。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadedMedia {
    /// 对应的资产元数据（文件名等来自真实列表 / 详情）。
    pub asset: MediaAsset,
    /// 真实下载结果。
    pub content: MediaContent,
}

impl DownloadedMedia {
    /// UTF-8 文本视图（仅 `text/plain`）。
    pub fn text(&self) -> Option<&str> {
        (self.content.media_type == "text/plain")
            .then(|| std::str::from_utf8(&self.content.data).ok())
            .flatten()
    }

    /// 真实字节的标准 Base64（供复制导出；UI 侧实现，不依赖客户端内部函数）。
    pub fn base64(&self) -> String {
        base64_encode(&self.content.data)
    }

    /// 用于浏览器 `data:` URL 的 MIME。
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.content.media_type, self.base64())
    }
}

/// 下载阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
// 状态枚举被页面与测试直接构造/解构，保持现有形状；每个控制器只持有一个实例。
#[allow(clippy::large_enum_variant)]
pub enum DownloadPhase {
    /// 未请求。
    Idle,
    /// 正在获取该资产的真实字节。
    Loading(String),
    /// 已取得真实字节。
    Ready(DownloadedMedia),
    /// 下载失败。
    Failed {
        /// 目标资产 id。
        id: String,
        /// 错误分类。
        error: MediaError,
    },
}

/// 文件夹表单当前正在编辑的对象。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderEdit {
    /// 重命名该文件夹。
    Rename(MediaFolder),
    /// 移动该文件夹。
    Move(MediaFolder),
}

/// 标签表单当前正在编辑的对象。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagEdit {
    /// 重命名该标签。
    Rename(MediaTag),
}

/// 表单的本地校验问题（不是服务端错误）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryFormProblem {
    /// 文件夹名称为空。
    FolderNameEmpty,
    /// 文件夹名称超过 100 个字符。
    FolderNameTooLong,
    /// 标签名称为空。
    TagNameEmpty,
    /// 标签名称超过 32 个字符。
    TagNameTooLong,
    /// 搜索关键字超过 200 个字符。
    SearchTooLong,
    /// 要添加的标签为空。
    TagsEmpty,
    /// 尚未选择资产。
    NoSelection,
    /// 没有正在编辑的对象（例如未点击重命名就保存）。
    NoEditTarget,
}

/// 写操作类别（同时用于 `Running` / `Failed` 状态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryActionKind {
    /// 创建文件夹。
    CreateFolder,
    /// 重命名文件夹。
    RenameFolder,
    /// 移动文件夹。
    MoveFolder,
    /// 删除文件夹（空或级联）。
    DeleteFolder,
    /// 创建标签。
    CreateTag,
    /// 重命名标签。
    RenameTag,
    /// 删除标签。
    DeleteTag,
    /// 设置 / 增加资产标签。
    SetTags,
    /// 移除资产标签。
    RemoveTag,
    /// 移动资产。
    MoveMedia,
    /// 复制资产。
    CopyMedia,
    /// 创建分享。
    CreateShare,
    /// 撤销分享。
    RevokeShare,
}

/// 一次成功写操作的真实结果（用于给用户展示服务端返回值）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryOutcome {
    /// 文件夹已创建。
    FolderCreated {
        /// 服务端返回的新文件夹。
        folder: MediaFolder,
    },
    /// 文件夹已更新（重命名 / 移动）。
    FolderUpdated {
        /// 服务端返回的更新后文件夹。
        folder: MediaFolder,
    },
    /// 文件夹已删除（含服务端真实删除数）。
    FolderDeleted {
        /// 被删除的文件夹（删除前元数据）。
        folder: MediaFolder,
        /// 服务端返回的 `{deletedMedia, cascade}`。
        deleted: MediaFolderDeleted,
    },
    /// 标签已创建。
    TagCreated {
        /// 服务端规范化后的新标签。
        tag: MediaTag,
    },
    /// 标签已重命名。
    TagUpdated {
        /// 服务端返回的更新后标签。
        tag: MediaTag,
    },
    /// 标签已删除。
    TagDeleted {
        /// 被删除的标签。
        tag: MediaTag,
    },
    /// 资产标签已更新（返回变更后的完整标签集）。
    TagsUpdated {
        /// 资产 id。
        media_id: String,
        /// 变更后的完整标签集。
        tags: Vec<MediaTag>,
        /// 本次使用的模式。
        mode: MediaTagMode,
    },
    /// 资产已移动。
    MediaMoved {
        /// 服务端返回的资产（含新 folderId）。
        asset: MediaAsset,
    },
    /// 资产已复制为新资产。
    MediaCopied {
        /// 服务端返回的新资产。
        asset: MediaAsset,
        /// 本次使用的冲突策略。
        conflict: MediaCopyConflict,
    },
    /// 分享已创建（含只返回一次的 token / URL）。
    ShareCreated {
        /// 服务端创建响应。
        created: MediaShareCreated,
    },
    /// 分享已撤销。
    ShareRevoked {
        /// 被撤销的分享 id。
        share_id: String,
    },
}

/// 写操作阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryActionPhase {
    /// 空闲。
    Idle,
    /// 正在执行。
    Running(LibraryActionKind),
    /// 失败（可重新发起）。
    Failed {
        /// 操作类别。
        kind: LibraryActionKind,
        /// 错误分类。
        error: MediaError,
    },
    /// 成功（保留真实结果直到用户发起下一次操作或关闭）。
    Done(LibraryOutcome),
}

/// 需要用户确认的操作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryConfirm {
    /// 没有待确认操作。
    None,
    /// 确认删除空文件夹。
    DeleteFolderEmpty {
        /// 目标文件夹。
        folder: MediaFolder,
    },
    /// 级联删除第一次确认（强警告，继续后还要最终确认）。
    DeleteFolderCascadeWarn {
        /// 目标文件夹。
        folder: MediaFolder,
    },
    /// 级联删除最终确认（确认后才真正发送 `?cascade=1`）。
    DeleteFolderCascadeFinal {
        /// 目标文件夹。
        folder: MediaFolder,
    },
    /// 确认以 overwrite 策略复制（会删除目标文件夹内同名资产）。
    OverwriteCopy {
        /// 源资产。
        media: MediaAsset,
        /// 目标文件夹；`None` 为根目录。
        folder_id: Option<String>,
    },
    /// 确认删除标签。
    DeleteTag {
        /// 目标标签。
        tag: MediaTag,
    },
}

/// 已通过本地校验、等待执行的写操作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingAction {
    /// 创建文件夹。
    CreateFolder {
        /// 已 trim 的名称。
        name: String,
        /// 父文件夹 id。
        parent_id: Option<String>,
    },
    /// 重命名文件夹。
    RenameFolder {
        /// 目标文件夹。
        folder: MediaFolder,
        /// 新名称。
        name: String,
    },
    /// 移动文件夹。
    MoveFolder {
        /// 目标文件夹。
        folder: MediaFolder,
        /// 新父文件夹；`None` 为根目录。
        parent_id: Option<String>,
    },
    /// 删除文件夹。
    DeleteFolder {
        /// 目标文件夹。
        folder: MediaFolder,
        /// 是否级联。
        cascade: bool,
    },
    /// 创建标签。
    CreateTag {
        /// 输入的名称（服务端负责规范化）。
        name: String,
    },
    /// 重命名标签。
    RenameTag {
        /// 目标标签。
        tag: MediaTag,
        /// 新名称。
        name: String,
    },
    /// 删除标签。
    DeleteTag {
        /// 目标标签。
        tag: MediaTag,
    },
    /// 设置 / 增加 / 移除资产标签。
    SetMediaTags {
        /// 资产 id。
        media_id: String,
        /// 标签名称。
        tags: Vec<String>,
        /// 模式。
        mode: MediaTagMode,
    },
    /// 移动资产。
    MoveMedia {
        /// 源资产。
        media: MediaAsset,
        /// 目标文件夹；`None` 为根目录。
        folder_id: Option<String>,
    },
    /// 复制资产。
    CopyMedia {
        /// 源资产。
        media: MediaAsset,
        /// 目标文件夹；`None` 为根目录。
        folder_id: Option<String>,
        /// 冲突策略。
        conflict: MediaCopyConflict,
    },
    /// 创建分享。
    CreateShare {
        /// 资产。
        media: MediaAsset,
        /// TTL（秒）。
        ttl_seconds: Option<u64>,
    },
    /// 撤销分享。
    RevokeShare {
        /// 目标分享。
        share: MediaShare,
    },
}

impl PendingAction {
    /// 对应的操作类别。
    pub fn kind(&self) -> LibraryActionKind {
        match self {
            Self::CreateFolder { .. } => LibraryActionKind::CreateFolder,
            Self::RenameFolder { .. } => LibraryActionKind::RenameFolder,
            Self::MoveFolder { .. } => LibraryActionKind::MoveFolder,
            Self::DeleteFolder { .. } => LibraryActionKind::DeleteFolder,
            Self::CreateTag { .. } => LibraryActionKind::CreateTag,
            Self::RenameTag { .. } => LibraryActionKind::RenameTag,
            Self::DeleteTag { .. } => LibraryActionKind::DeleteTag,
            Self::SetMediaTags { mode, .. } => match mode {
                MediaTagMode::Remove => LibraryActionKind::RemoveTag,
                MediaTagMode::Set | MediaTagMode::Add => LibraryActionKind::SetTags,
            },
            Self::MoveMedia { .. } => LibraryActionKind::MoveMedia,
            Self::CopyMedia { .. } => LibraryActionKind::CopyMedia,
            Self::CreateShare { .. } => LibraryActionKind::CreateShare,
            Self::RevokeShare { .. } => LibraryActionKind::RevokeShare,
        }
    }
}

/// Media 页面使用的 Base64 编码（标准字母表 + `=` 补齐；与客户端 / 网关一致）。
pub fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let a = chunk[0];
        let b = chunk.get(1).copied().unwrap_or(0);
        let c = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(a >> 2) as usize] as char);
        out.push(TABLE[(((a & 0x03) << 4) | (b >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b & 0x0F) << 2) | (c >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(c & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 控制器：无窗口、可单测的状态机
// ---------------------------------------------------------------------------

fn invalid_response_error() -> MediaError {
    MediaError {
        kind: MediaErrorKind::InvalidResponse,
        status: None,
    }
}

fn validate_folder_name(name: &str) -> Result<String, LibraryFormProblem> {
    let name = name.trim();
    if name.is_empty() {
        return Err(LibraryFormProblem::FolderNameEmpty);
    }
    if name.chars().count() > MEDIA_FOLDER_NAME_MAX_CHARS {
        return Err(LibraryFormProblem::FolderNameTooLong);
    }
    Ok(name.to_owned())
}

/// 与服务端同样粗略地规范化标签名，用于本地长度校验（服务端仍是权威）。
fn normalized_tag(name: &str) -> String {
    let trimmed = name.trim().trim_start_matches('#').trim();
    trimmed
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn validate_tag_name(name: &str) -> Result<String, LibraryFormProblem> {
    let raw = name.trim();
    let normalized = normalized_tag(raw);
    if normalized.is_empty() {
        return Err(LibraryFormProblem::TagNameEmpty);
    }
    if normalized.chars().count() > MEDIA_TAG_NAME_MAX_CHARS {
        return Err(LibraryFormProblem::TagNameTooLong);
    }
    Ok(raw.to_owned())
}

fn apply_properties_to_asset(asset: &mut MediaAsset, properties: &MediaProperties) {
    asset.filename = properties.filename.clone();
    asset.media_type = properties.media_type.clone();
    asset.size = properties.size;
    asset.sha256 = properties.sha256.clone();
    asset.created_at = properties.created_at;
    asset.folder_id = properties.folder_id.clone();
}

impl MediaController {
    /// 当前文件夹资源。
    pub fn folders(&self) -> &LibraryLoad<Vec<MediaFolder>> {
        &self.folders
    }

    /// 当前标签资源。
    pub fn tags(&self) -> &LibraryLoad<Vec<MediaTag>> {
        &self.tags
    }

    /// 当前分享资源（不含 token）。
    pub fn shares(&self) -> &LibraryLoad<Vec<MediaShare>> {
        &self.shares
    }

    /// 当前选中用于管理的资产。
    pub fn selected(&self) -> Option<&MediaAsset> {
        self.selected.as_ref()
    }

    /// 选中资产的属性阶段。
    pub fn properties(&self) -> &PropertiesPhase {
        &self.properties
    }

    /// 缩略图阶段。
    pub fn thumbnail(&self) -> &ThumbnailPhase {
        &self.thumbnail
    }

    /// 下载阶段。
    pub fn download(&self) -> &DownloadPhase {
        &self.download
    }

    /// 待确认的操作。
    pub fn confirm(&self) -> &LibraryConfirm {
        &self.confirm
    }

    /// 写操作阶段。
    pub fn action(&self) -> &LibraryActionPhase {
        &self.action
    }

    /// 已通过本地校验、尚未开始的写操作。
    pub fn pending(&self) -> Option<&PendingAction> {
        self.pending.as_ref()
    }

    /// 只返回一次的分享创建结果（token / URL）。
    pub fn share_created(&self) -> Option<&MediaShareCreated> {
        self.share_created.as_ref()
    }

    /// 创建分享时使用的 TTL（秒）。
    pub fn share_ttl_seconds(&self) -> u64 {
        self.share_ttl_seconds
    }

    /// 复制时选择的冲突策略。
    pub fn copy_conflict(&self) -> MediaCopyConflict {
        self.copy_conflict
    }

    /// 正在编辑的文件夹（重命名 / 移动）。
    pub fn folder_edit(&self) -> Option<&FolderEdit> {
        self.folder_edit.as_ref()
    }

    /// 正在编辑的标签（重命名）。
    pub fn tag_edit(&self) -> Option<&TagEdit> {
        self.tag_edit.as_ref()
    }

    /// 最近一次本地表单校验问题。
    pub fn form_problem(&self) -> Option<LibraryFormProblem> {
        self.form_problem
    }

    /// 是否有写操作正在执行。
    pub fn action_running(&self) -> bool {
        matches!(self.action, LibraryActionPhase::Running(_))
    }

    /// 上传将使用的文件夹：仅当当前文件夹筛选是具体文件夹时使用它；根 / 未归档 / 全部为根。
    pub fn upload_folder(&self) -> Option<String> {
        self.folder_filter
            .as_deref()
            .filter(|id| *id != "root" && *id != "unfiled")
            .map(str::to_owned)
    }

    /// 某个文件夹从根到自身的显示名称路径；未知文件夹回退为 id。
    pub fn folder_path_names(&self, folder_id: &str) -> Vec<String> {
        let Some(folders) = self.folders.ready() else {
            return vec![folder_id.to_owned()];
        };
        let mut names = Vec::new();
        let mut cursor = Some(folder_id.to_owned());
        let mut guard = 0usize;
        while let Some(id) = cursor {
            if guard >= 64 {
                break;
            }
            guard += 1;
            let Some(folder) = folders.iter().find(|folder| folder.id == id) else {
                if names.is_empty() {
                    names.push(folder_id.to_owned());
                }
                break;
            };
            names.push(folder.name.clone());
            cursor = folder.parent_id.clone();
        }
        names.reverse();
        if names.is_empty() {
            names.push(folder_id.to_owned());
        }
        names
    }

    /// 文件夹的显示标签：`None`（或 `"root"` / `"unfiled"`）显示为根目录，其余为名称路径。
    pub fn folder_label(&self, folder_id: Option<&str>, lang: Lang) -> String {
        match folder_id {
            None => library_text(lang, LT::DestinationRoot).to_owned(),
            Some(id) if id == "root" || id == "unfiled" => {
                library_text(lang, LT::DestinationRoot).to_owned()
            }
            Some(id) => self.folder_path_names(id).join(" / "),
        }
    }

    /// 上传卡片显示的"上传目标"提示（当前文件夹筛选）。
    pub fn upload_folder_notice(&self, lang: Lang) -> String {
        let target = match self.upload_folder() {
            Some(id) => self.folder_path_names(&id).join(" / "),
            None => library_text(lang, LT::RootFolder).to_owned(),
        };
        library_text(lang, LT::UploadTarget).replace("{folder}", &target)
    }

    // ------------------------------------------------------------- 资源加载

    /// 开始加载文件夹；加载中拒绝。
    pub fn begin_folders(&mut self) -> Option<u64> {
        if self.folders.is_loading() {
            return None;
        }
        self.folders_epoch = self.folders_epoch.wrapping_add(1);
        self.folders = LibraryLoad::Loading;
        Some(self.folders_epoch)
    }

    /// 收回文件夹结果；过期 epoch 被丢弃。
    pub fn apply_folders(
        &mut self,
        epoch: u64,
        result: Result<Vec<MediaFolder>, MediaError>,
    ) -> Option<MediaEvent> {
        if epoch != self.folders_epoch || !matches!(self.folders, LibraryLoad::Loading) {
            return None;
        }
        match result {
            Ok(items) => {
                self.folders = LibraryLoad::Ready(items);
                None
            }
            Err(error) => {
                let unauthenticated = error.is_unauthenticated();
                self.folders = LibraryLoad::Failed(error);
                unauthenticated.then_some(MediaEvent::Unauthenticated)
            }
        }
    }

    /// 开始加载标签；加载中拒绝。
    pub fn begin_tags(&mut self) -> Option<u64> {
        if self.tags.is_loading() {
            return None;
        }
        self.tags_epoch = self.tags_epoch.wrapping_add(1);
        self.tags = LibraryLoad::Loading;
        Some(self.tags_epoch)
    }

    /// 收回标签结果；过期 epoch 被丢弃。
    pub fn apply_tags(
        &mut self,
        epoch: u64,
        result: Result<Vec<MediaTag>, MediaError>,
    ) -> Option<MediaEvent> {
        if epoch != self.tags_epoch || !matches!(self.tags, LibraryLoad::Loading) {
            return None;
        }
        match result {
            Ok(items) => {
                self.tags = LibraryLoad::Ready(items);
                None
            }
            Err(error) => {
                let unauthenticated = error.is_unauthenticated();
                self.tags = LibraryLoad::Failed(error);
                unauthenticated.then_some(MediaEvent::Unauthenticated)
            }
        }
    }

    /// 开始加载分享列表；加载中拒绝。
    pub fn begin_shares(&mut self) -> Option<u64> {
        if self.shares.is_loading() {
            return None;
        }
        self.shares_epoch = self.shares_epoch.wrapping_add(1);
        self.shares = LibraryLoad::Loading;
        Some(self.shares_epoch)
    }

    /// 收回分享列表结果；过期 epoch 被丢弃。
    pub fn apply_shares(
        &mut self,
        epoch: u64,
        result: Result<Vec<MediaShare>, MediaError>,
    ) -> Option<MediaEvent> {
        if epoch != self.shares_epoch || !matches!(self.shares, LibraryLoad::Loading) {
            return None;
        }
        match result {
            Ok(items) => {
                self.shares = LibraryLoad::Ready(items);
                None
            }
            Err(error) => {
                let unauthenticated = error.is_unauthenticated();
                self.shares = LibraryLoad::Failed(error);
                unauthenticated.then_some(MediaEvent::Unauthenticated)
            }
        }
    }

    // ------------------------------------------------------------- 选中与只读

    /// 选择要管理的资产并清空上一个资产的属性 / 缩略图 / 下载状态；写操作进行中拒绝。
    pub fn select_media(&mut self, asset: MediaAsset) -> bool {
        if self.action_running() {
            return false;
        }
        self.reset_asset_views();
        self.selected = Some(asset);
        true
    }

    /// 关闭当前资产的属性 / 缩略图 / 下载状态并清除选中；在途结果全部失效。
    pub fn clear_selection(&mut self) {
        self.reset_asset_views();
        self.selected = None;
    }

    fn reset_asset_views(&mut self) {
        self.properties_epoch = self.properties_epoch.wrapping_add(1);
        self.thumbnail_epoch = self.thumbnail_epoch.wrapping_add(1);
        self.download_epoch = self.download_epoch.wrapping_add(1);
        self.properties = PropertiesPhase::Closed;
        self.thumbnail = ThumbnailPhase::Idle;
        self.download = DownloadPhase::Idle;
        self.confirm = LibraryConfirm::None;
        self.pending = None;
        self.folder_edit = None;
        self.tag_edit = None;
        self.form_problem = None;
    }

    /// 开始读取属性；加载中拒绝。
    pub fn begin_properties(&mut self, id: &str) -> Option<u64> {
        if matches!(self.properties, PropertiesPhase::Loading(_)) {
            return None;
        }
        self.properties_epoch = self.properties_epoch.wrapping_add(1);
        self.properties = PropertiesPhase::Loading(id.to_owned());
        Some(self.properties_epoch)
    }

    /// 收回属性结果；资产 id 不一致视为无效响应。
    pub fn apply_properties(
        &mut self,
        epoch: u64,
        id: &str,
        result: Result<MediaProperties, MediaError>,
    ) -> Option<MediaEvent> {
        if epoch != self.properties_epoch
            || self.properties != PropertiesPhase::Loading(id.to_owned())
        {
            return None;
        }
        let failure = match result {
            Ok(properties) if properties.id == id => {
                if let Some(selected) = self.selected.as_mut()
                    && selected.id == id
                {
                    apply_properties_to_asset(selected, &properties);
                }
                if let Some(item) = self.items.iter_mut().find(|item| item.id == id) {
                    apply_properties_to_asset(item, &properties);
                }
                self.properties = PropertiesPhase::Ready(properties);
                return None;
            }
            Ok(_) => invalid_response_error(),
            Err(error) => error,
        };
        let unauthenticated = failure.is_unauthenticated();
        self.properties = PropertiesPhase::Failed {
            id: id.to_owned(),
            error: failure,
        };
        unauthenticated.then_some(MediaEvent::Unauthenticated)
    }

    /// 开始请求缩略图；加载中拒绝。
    pub fn begin_thumbnail(&mut self, id: &str) -> Option<u64> {
        if matches!(self.thumbnail, ThumbnailPhase::Loading(_)) {
            return None;
        }
        self.thumbnail_epoch = self.thumbnail_epoch.wrapping_add(1);
        self.thumbnail = ThumbnailPhase::Loading(id.to_owned());
        Some(self.thumbnail_epoch)
    }

    /// 收回缩略图结果：501（`NotImplemented`）记录为明确的"不支持"，其余错误如实记录；
    /// 空字节视为无效响应，绝不显示假图。
    pub fn apply_thumbnail(
        &mut self,
        epoch: u64,
        id: &str,
        result: Result<Vec<u8>, MediaError>,
    ) -> Option<MediaEvent> {
        if epoch != self.thumbnail_epoch || self.thumbnail != ThumbnailPhase::Loading(id.to_owned())
        {
            return None;
        }
        match result {
            Ok(bytes) if !bytes.is_empty() => {
                self.thumbnail = ThumbnailPhase::Ready {
                    id: id.to_owned(),
                    bytes,
                };
                None
            }
            Ok(_) => {
                self.thumbnail = ThumbnailPhase::Failed {
                    id: id.to_owned(),
                    error: invalid_response_error(),
                };
                None
            }
            Err(error) if error.kind == MediaErrorKind::NotImplemented => {
                self.thumbnail = ThumbnailPhase::Unsupported(id.to_owned());
                None
            }
            Err(error) => {
                let unauthenticated = error.is_unauthenticated();
                self.thumbnail = ThumbnailPhase::Failed {
                    id: id.to_owned(),
                    error,
                };
                unauthenticated.then_some(MediaEvent::Unauthenticated)
            }
        }
    }

    /// 开始下载；加载中拒绝。
    pub fn begin_download(&mut self, id: &str) -> Option<u64> {
        if matches!(self.download, DownloadPhase::Loading(_)) {
            return None;
        }
        self.download_epoch = self.download_epoch.wrapping_add(1);
        self.download = DownloadPhase::Loading(id.to_owned());
        Some(self.download_epoch)
    }

    /// 收回下载结果：校验内容与已知元数据（id / 类型 / 大小 / sha256）一致，否则视为无效
    /// 响应，不把不可信字节交给导出。
    pub fn apply_download(
        &mut self,
        epoch: u64,
        id: &str,
        result: Result<MediaContent, MediaError>,
    ) -> Option<MediaEvent> {
        if epoch != self.download_epoch || self.download != DownloadPhase::Loading(id.to_owned()) {
            return None;
        }
        let failure = match result {
            Ok(content) => {
                let asset = self
                    .selected
                    .clone()
                    .filter(|asset| asset.id == id)
                    .or_else(|| self.items.iter().find(|asset| asset.id == id).cloned());
                match asset {
                    Some(asset)
                        if content.id == id
                            && content.media_type == asset.media_type
                            && content.size == asset.size
                            && content.sha256 == asset.sha256 =>
                    {
                        self.download = DownloadPhase::Ready(DownloadedMedia { asset, content });
                        return None;
                    }
                    _ => invalid_response_error(),
                }
            }
            Err(error) => error,
        };
        let unauthenticated = failure.is_unauthenticated();
        self.download = DownloadPhase::Failed {
            id: id.to_owned(),
            error: failure,
        };
        unauthenticated.then_some(MediaEvent::Unauthenticated)
    }

    // ------------------------------------------------------------- 本地表单

    /// 设置分享 TTL（秒）；必须在 60 秒 ..= 30 天内，否则保持原值并返回 `false`。
    pub fn set_share_ttl(&mut self, seconds: u64) -> bool {
        if !(MEDIA_SHARE_MIN_TTL_SECONDS..=MEDIA_SHARE_MAX_TTL_SECONDS).contains(&seconds)
            || self.share_ttl_seconds == seconds
        {
            return false;
        }
        self.share_ttl_seconds = seconds;
        true
    }

    /// 选择复制冲突策略；写操作进行中拒绝。
    pub fn set_copy_conflict(&mut self, conflict: MediaCopyConflict) -> bool {
        if self.action_running() || self.copy_conflict == conflict {
            return false;
        }
        self.copy_conflict = conflict;
        true
    }

    /// 关闭一次性 token / URL 展示；关闭后无法再从页面取回明文。
    pub fn dismiss_share_created(&mut self) -> bool {
        self.share_created.take().is_some()
    }

    /// 开始编辑文件夹名称（预填输入框由页面完成）；写操作进行中拒绝。
    pub fn begin_folder_rename(&mut self, folder: MediaFolder) -> bool {
        if self.action_running() {
            return false;
        }
        self.folder_edit = Some(FolderEdit::Rename(folder));
        self.form_problem = None;
        true
    }

    /// 开始移动文件夹（选择父级）；写操作进行中拒绝。
    pub fn begin_folder_move(&mut self, folder: MediaFolder) -> bool {
        if self.action_running() {
            return false;
        }
        self.folder_edit = Some(FolderEdit::Move(folder));
        self.form_problem = None;
        true
    }

    /// 取消文件夹编辑。
    pub fn cancel_folder_edit(&mut self) -> bool {
        let had = self.folder_edit.take().is_some();
        self.form_problem = None;
        had
    }

    /// 开始编辑标签名称；写操作进行中拒绝。
    pub fn begin_tag_rename(&mut self, tag: MediaTag) -> bool {
        if self.action_running() {
            return false;
        }
        self.tag_edit = Some(TagEdit::Rename(tag));
        self.form_problem = None;
        true
    }

    /// 取消标签编辑。
    pub fn cancel_tag_edit(&mut self) -> bool {
        let had = self.tag_edit.take().is_some();
        self.form_problem = None;
        had
    }

    /// 应用文件名搜索（本地拒绝超过 200 字符的输入，不改变当前搜索）。
    pub fn request_search(&mut self, query: &str) -> bool {
        let trimmed = query.trim();
        if trimmed.chars().count() > MEDIA_SEARCH_MAX_CHARS {
            self.form_problem = Some(LibraryFormProblem::SearchTooLong);
            return false;
        }
        self.form_problem = None;
        self.set_search_query(Some(trimmed))
    }

    /// 清除全部筛选（类型 / 文件夹 / 标签 / 搜索）。
    pub fn clear_filters(&mut self) -> bool {
        let mut changed = self.set_filter(None);
        changed |= self.set_folder_filter(None);
        changed |= self.set_tag_filter(None);
        changed |= self.set_search_query(None);
        self.form_problem = None;
        changed
    }

    // ------------------------------------------------------------- 写请求准备

    /// 准备创建文件夹（写在当前文件夹下）；名称不合法时记录表单问题并返回 `false`。
    pub fn request_create_folder(&mut self, name: &str, parent_id: Option<&str>) -> bool {
        if self.action_running() {
            return false;
        }
        match validate_folder_name(name) {
            Ok(name) => {
                self.pending = Some(PendingAction::CreateFolder {
                    name,
                    parent_id: parent_id.map(str::to_owned),
                });
                self.form_problem = None;
                true
            }
            Err(problem) => {
                self.form_problem = Some(problem);
                false
            }
        }
    }

    /// 提交文件夹重命名（需先 [`begin_folder_rename`](Self::begin_folder_rename)）。
    pub fn request_rename_folder(&mut self, name: &str) -> bool {
        if self.action_running() {
            return false;
        }
        let Some(FolderEdit::Rename(folder)) = self.folder_edit.clone() else {
            self.form_problem = Some(LibraryFormProblem::NoEditTarget);
            return false;
        };
        match validate_folder_name(name) {
            Ok(name) => {
                self.pending = Some(PendingAction::RenameFolder { folder, name });
                self.folder_edit = None;
                self.form_problem = None;
                true
            }
            Err(problem) => {
                self.form_problem = Some(problem);
                false
            }
        }
    }

    /// 提交文件夹移动（需先 [`begin_folder_move`](Self::begin_folder_move)）；`None` 为根目录。
    pub fn request_move_folder(&mut self, parent_id: Option<&str>) -> bool {
        if self.action_running() {
            return false;
        }
        let Some(FolderEdit::Move(folder)) = self.folder_edit.clone() else {
            self.form_problem = Some(LibraryFormProblem::NoEditTarget);
            return false;
        };
        self.pending = Some(PendingAction::MoveFolder {
            folder,
            parent_id: parent_id.map(str::to_owned),
        });
        self.folder_edit = None;
        self.form_problem = None;
        true
    }

    /// 准备创建标签（服务端规范化名称，重名 409）。
    pub fn request_create_tag(&mut self, name: &str) -> bool {
        if self.action_running() {
            return false;
        }
        match validate_tag_name(name) {
            Ok(name) => {
                self.pending = Some(PendingAction::CreateTag { name });
                self.form_problem = None;
                true
            }
            Err(problem) => {
                self.form_problem = Some(problem);
                false
            }
        }
    }

    /// 提交标签重命名（需先 [`begin_tag_rename`](Self::begin_tag_rename)）。
    pub fn request_rename_tag(&mut self, name: &str) -> bool {
        if self.action_running() {
            return false;
        }
        let Some(TagEdit::Rename(tag)) = self.tag_edit.clone() else {
            self.form_problem = Some(LibraryFormProblem::NoEditTarget);
            return false;
        };
        match validate_tag_name(name) {
            Ok(name) => {
                self.pending = Some(PendingAction::RenameTag { tag, name });
                self.tag_edit = None;
                self.form_problem = None;
                true
            }
            Err(problem) => {
                self.form_problem = Some(problem);
                false
            }
        }
    }

    /// 请求删除文件夹：空文件夹一次确认；级联删除进入强警告（还需最终确认）。
    pub fn request_delete_folder(&mut self, folder: MediaFolder, cascade: bool) -> bool {
        if self.action_running() {
            return false;
        }
        self.pending = None;
        self.form_problem = None;
        self.confirm = if cascade {
            LibraryConfirm::DeleteFolderCascadeWarn { folder }
        } else {
            LibraryConfirm::DeleteFolderEmpty { folder }
        };
        true
    }

    /// 级联删除第一次确认：警告 → 最终确认；其他确认状态不变。
    pub fn advance_cascade_confirm(&mut self) -> bool {
        match self.confirm.clone() {
            LibraryConfirm::DeleteFolderCascadeWarn { folder } => {
                self.confirm = LibraryConfirm::DeleteFolderCascadeFinal { folder };
                true
            }
            _ => false,
        }
    }

    /// 请求删除标签（确认后才真正发送 DELETE）。
    pub fn request_delete_tag(&mut self, tag: MediaTag) -> bool {
        if self.action_running() {
            return false;
        }
        self.pending = None;
        self.form_problem = None;
        self.confirm = LibraryConfirm::DeleteTag { tag };
        true
    }

    /// 取消当前确认；没有确认时返回 `false`。
    pub fn cancel_confirm(&mut self) -> bool {
        let had = !matches!(self.confirm, LibraryConfirm::None);
        self.confirm = LibraryConfirm::None;
        had
    }

    /// 把当前确认转成待执行的写操作（级联警告状态返回 `false`，必须先
    /// [`advance_cascade_confirm`](Self::advance_cascade_confirm)）。
    pub fn confirm_current(&mut self) -> bool {
        if self.action_running() {
            return false;
        }
        let next = match self.confirm.clone() {
            LibraryConfirm::DeleteFolderEmpty { folder } => PendingAction::DeleteFolder {
                folder,
                cascade: false,
            },
            LibraryConfirm::DeleteFolderCascadeFinal { folder } => PendingAction::DeleteFolder {
                folder,
                cascade: true,
            },
            LibraryConfirm::OverwriteCopy { media, folder_id } => PendingAction::CopyMedia {
                media,
                folder_id,
                conflict: MediaCopyConflict::Overwrite,
            },
            LibraryConfirm::DeleteTag { tag } => PendingAction::DeleteTag { tag },
            LibraryConfirm::None | LibraryConfirm::DeleteFolderCascadeWarn { .. } => {
                return false;
            }
        };
        self.confirm = LibraryConfirm::None;
        self.pending = Some(next);
        self.form_problem = None;
        true
    }

    /// 准备对选中资产设置 / 增加 / 移除标签；`mode = Remove` 时不存在标签名被忽略。
    pub fn request_set_selected_tags(&mut self, tags: Vec<String>, mode: MediaTagMode) -> bool {
        if self.action_running() {
            return false;
        }
        let Some(media) = self.selected.clone() else {
            self.form_problem = Some(LibraryFormProblem::NoSelection);
            return false;
        };
        let cleaned: Vec<String> = tags
            .into_iter()
            .map(|tag| tag.trim().to_owned())
            .filter(|tag| !tag.is_empty())
            .collect();
        if mode != MediaTagMode::Set && cleaned.is_empty() {
            self.form_problem = Some(LibraryFormProblem::TagsEmpty);
            return false;
        }
        self.pending = Some(PendingAction::SetMediaTags {
            media_id: media.id,
            tags: cleaned,
            mode,
        });
        self.form_problem = None;
        true
    }

    /// 准备移动选中资产；`None` 为根目录。
    pub fn request_move_selected(&mut self, folder_id: Option<&str>) -> bool {
        if self.action_running() {
            return false;
        }
        let Some(media) = self.selected.clone() else {
            self.form_problem = Some(LibraryFormProblem::NoSelection);
            return false;
        };
        self.pending = Some(PendingAction::MoveMedia {
            media,
            folder_id: folder_id.map(str::to_owned),
        });
        self.form_problem = None;
        true
    }

    /// 准备复制选中资产：`overwrite` 先进入确认状态，其余策略直接成为待执行操作。
    pub fn request_copy_selected(
        &mut self,
        folder_id: Option<&str>,
        conflict: MediaCopyConflict,
    ) -> bool {
        if self.action_running() {
            return false;
        }
        let Some(media) = self.selected.clone() else {
            self.form_problem = Some(LibraryFormProblem::NoSelection);
            return false;
        };
        self.pending = None;
        self.form_problem = None;
        if conflict == MediaCopyConflict::Overwrite {
            self.confirm = LibraryConfirm::OverwriteCopy {
                media,
                folder_id: folder_id.map(str::to_owned),
            };
        } else {
            self.pending = Some(PendingAction::CopyMedia {
                media,
                folder_id: folder_id.map(str::to_owned),
                conflict,
            });
        }
        true
    }

    /// 准备为选中资产创建只读分享（使用当前 TTL）。
    pub fn request_create_share(&mut self) -> bool {
        if self.action_running() {
            return false;
        }
        let Some(media) = self.selected.clone() else {
            self.form_problem = Some(LibraryFormProblem::NoSelection);
            return false;
        };
        self.pending = Some(PendingAction::CreateShare {
            media,
            ttl_seconds: Some(self.share_ttl_seconds),
        });
        self.form_problem = None;
        true
    }

    /// 准备撤销分享。
    pub fn request_revoke_share(&mut self, share: MediaShare) -> bool {
        if self.action_running() {
            return false;
        }
        self.pending = Some(PendingAction::RevokeShare { share });
        self.form_problem = None;
        true
    }

    // ------------------------------------------------------------- 写操作执行

    /// 开始待执行写操作并返回 `(epoch, 待执行操作)`；没有待执行项或正在执行时返回 `None`。
    /// 开始新的分享创建会丢弃此前未关闭的一次性 token 展示。
    pub fn begin_action(&mut self) -> Option<(u64, PendingAction)> {
        if self.action_running() {
            return None;
        }
        let pending = self.pending.take()?;
        if matches!(pending, PendingAction::CreateShare { .. }) {
            self.share_created = None;
        }
        self.action_epoch = self.action_epoch.wrapping_add(1);
        self.action = LibraryActionPhase::Running(pending.kind());
        self.form_problem = None;
        Some((self.action_epoch, pending))
    }

    /// 收回写操作结果：成功时更新相关本地缓存并进入 `Done`；失败保留真实错误（401 事件）。
    pub fn apply_action(
        &mut self,
        epoch: u64,
        result: Result<LibraryOutcome, MediaError>,
    ) -> Option<MediaEvent> {
        if epoch != self.action_epoch {
            return None;
        }
        let kind = match &self.action {
            LibraryActionPhase::Running(kind) => *kind,
            _ => return None,
        };
        match result {
            Ok(outcome) => {
                self.absorb_outcome(&outcome);
                self.pending = None;
                self.form_problem = None;
                self.action = LibraryActionPhase::Done(outcome);
                None
            }
            Err(error) => {
                let unauthenticated = error.is_unauthenticated();
                self.action = LibraryActionPhase::Failed { kind, error };
                unauthenticated.then_some(MediaEvent::Unauthenticated)
            }
        }
    }

    /// 关闭成功 / 失败提示；执行中或已空闲时返回 `false`。
    pub fn dismiss_action(&mut self) -> bool {
        if matches!(
            self.action,
            LibraryActionPhase::Idle | LibraryActionPhase::Running(_)
        ) {
            return false;
        }
        self.action = LibraryActionPhase::Idle;
        true
    }

    fn absorb_outcome(&mut self, outcome: &LibraryOutcome) {
        match outcome {
            LibraryOutcome::FolderCreated { folder } => {
                if let LibraryLoad::Ready(items) = &mut self.folders
                    && !items.iter().any(|existing| existing.id == folder.id)
                {
                    items.push(folder.clone());
                }
            }
            LibraryOutcome::FolderUpdated { folder } => {
                if let LibraryLoad::Ready(items) = &mut self.folders
                    && let Some(existing) = items.iter_mut().find(|item| item.id == folder.id)
                {
                    *existing = folder.clone();
                }
            }
            LibraryOutcome::FolderDeleted { folder, .. } => {
                if let LibraryLoad::Ready(items) = &mut self.folders {
                    items.retain(|item| item.id != folder.id);
                }
                if self.folder_filter.as_deref() == Some(folder.id.as_str()) {
                    self.folder_filter = None;
                }
                if self
                    .selected
                    .as_ref()
                    .is_some_and(|asset| asset.folder_id.as_deref() == Some(folder.id.as_str()))
                {
                    self.reset_asset_views();
                    self.selected = None;
                }
            }
            LibraryOutcome::TagCreated { tag } => {
                if let LibraryLoad::Ready(items) = &mut self.tags
                    && !items.iter().any(|existing| existing.id == tag.id)
                {
                    items.push(tag.clone());
                }
            }
            LibraryOutcome::TagUpdated { tag } => {
                if let LibraryLoad::Ready(items) = &mut self.tags
                    && let Some(existing) = items.iter_mut().find(|item| item.id == tag.id)
                {
                    *existing = tag.clone();
                }
                if let PropertiesPhase::Ready(properties) = &mut self.properties
                    && let Some(existing) =
                        properties.tags.iter_mut().find(|item| item.id == tag.id)
                {
                    *existing = tag.clone();
                }
            }
            LibraryOutcome::TagDeleted { tag } => {
                if let LibraryLoad::Ready(items) = &mut self.tags {
                    items.retain(|item| item.id != tag.id);
                }
                if self.tag_filter.as_deref() == Some(tag.name.as_str()) {
                    self.tag_filter = None;
                }
                if let PropertiesPhase::Ready(properties) = &mut self.properties {
                    properties.tags.retain(|item| item.id != tag.id);
                }
            }
            LibraryOutcome::TagsUpdated { media_id, tags, .. } => {
                if let PropertiesPhase::Ready(properties) = &mut self.properties
                    && properties.id == *media_id
                {
                    properties.tags = tags.clone();
                }
            }
            LibraryOutcome::MediaMoved { asset } => {
                if let Some(selected) = self.selected.as_mut()
                    && selected.id == asset.id
                {
                    *selected = asset.clone();
                }
                if let Some(item) = self.items.iter_mut().find(|item| item.id == asset.id) {
                    *item = asset.clone();
                }
            }
            LibraryOutcome::MediaCopied { .. } => {}
            LibraryOutcome::ShareCreated { created } => {
                self.share_created = Some(created.clone());
            }
            LibraryOutcome::ShareRevoked { share_id } => {
                if self
                    .share_created
                    .as_ref()
                    .is_some_and(|created| created.share.id == *share_id)
                {
                    self.share_created = None;
                }
                if let LibraryLoad::Ready(items) = &mut self.shares {
                    items.retain(|item| item.id != *share_id);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 页面内三语文案（zh-CN / en-US / ar），不改共享 i18n.rs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LT {
    LibraryTitle,
    Manage,
    Retry,
    Cancel,
    Refresh,
    RootFolder,
    DestinationRoot,
    UploadTarget,
    FoldersTitle,
    FolderAll,
    FolderEmpty,
    FolderCreatePlaceholder,
    FolderCreateAction,
    FolderCreateHint,
    FolderRename,
    FolderSave,
    FolderMove,
    FolderMoveHint,
    FolderMoveRoot,
    FolderEditCancel,
    FolderDeleteEmpty,
    FolderDeleteCascade,
    FolderLoading,
    FolderLoadFailed,
    FolderDeleteEmptyConfirm,
    FolderDeleteCascadeWarn,
    FolderDeleteCascadeNext,
    FolderDeleteCascadeFinal,
    ConfirmDelete,
    FolderCreated,
    FolderUpdated,
    FolderDeleted,
    TagsTitle,
    TagCreatePlaceholder,
    TagCreateAction,
    TagEmpty,
    TagFilter,
    TagRename,
    TagSave,
    TagDelete,
    TagDeleteConfirm,
    TagLoading,
    TagLoadFailed,
    TagCreated,
    TagUpdated,
    TagDeleted,
    TagFilterActive,
    TagsUpdatedNotice,
    SearchPlaceholder,
    SearchAction,
    SearchClear,
    FilterNone,
    ClearFilters,
    SelectedTitle,
    SelectedClose,
    SelectHint,
    PropertiesTitle,
    PropertiesLoading,
    PropertiesFailed,
    PropertiesRetry,
    FieldFilename,
    FieldMime,
    FieldSize,
    FieldSha,
    FieldFolder,
    FieldTags,
    FieldCreated,
    FieldId,
    TagsNone,
    AssetTagsTitle,
    AssetTagsHint,
    AssetTagsClear,
    MoveTitle,
    CopyTitle,
    CopyConflictLabel,
    ConflictRename,
    ConflictFail,
    ConflictOverwrite,
    MoveDone,
    CopyDone,
    OverwriteConfirm,
    OverwriteConfirmAction,
    ActionRunning,
    ActionFailed,
    DownloadAction,
    Downloading,
    DownloadFailed,
    DownloadDone,
    DownloadNativeHint,
    DownloadWebHint,
    DownloadCopyText,
    DownloadCopyBase64,
    DownloadSaveBrowser,
    DownloadTextUnavailable,
    DownloadCopyHint,
    DownloadRetry,
    ThumbnailAction,
    ThumbnailLoading,
    ThumbnailUnsupported,
    ThumbnailFailed,
    ThumbnailReady,
    SharesTitle,
    ShareTtlLabel,
    Ttl1Hour,
    Ttl1Day,
    Ttl7Days,
    Ttl30Days,
    ShareCreateAction,
    ShareCreatedOnce,
    ShareTokenLabel,
    ShareUrlLabel,
    ShareCopyToken,
    ShareCopyUrl,
    SharePublicHint,
    ShareDismiss,
    ShareListEmpty,
    ShareStatusActive,
    ShareStatusExpired,
    ShareStatusRevoked,
    ShareRevoke,
    ShareLoading,
    ShareLoadFailed,
    ShareCreatedNotice,
    ShareRevokedNotice,
    ShareExpiresFormat,
    ShareMediaFormat,
    ShareSelectFirst,
    ProblemFolderNameEmpty,
    ProblemFolderNameTooLong,
    ProblemTagNameEmpty,
    ProblemTagNameTooLong,
    ProblemSearchTooLong,
    ProblemTagsEmpty,
    ProblemNoSelection,
    ProblemNoEditTarget,
}

#[cfg(test)]
impl LT {
    const ALL: &'static [LT] = &[
        Self::LibraryTitle,
        Self::Manage,
        Self::Retry,
        Self::Cancel,
        Self::Refresh,
        Self::RootFolder,
        Self::DestinationRoot,
        Self::UploadTarget,
        Self::FoldersTitle,
        Self::FolderAll,
        Self::FolderEmpty,
        Self::FolderCreatePlaceholder,
        Self::FolderCreateAction,
        Self::FolderCreateHint,
        Self::FolderRename,
        Self::FolderSave,
        Self::FolderMove,
        Self::FolderMoveHint,
        Self::FolderMoveRoot,
        Self::FolderEditCancel,
        Self::FolderDeleteEmpty,
        Self::FolderDeleteCascade,
        Self::FolderLoading,
        Self::FolderLoadFailed,
        Self::FolderDeleteEmptyConfirm,
        Self::FolderDeleteCascadeWarn,
        Self::FolderDeleteCascadeNext,
        Self::FolderDeleteCascadeFinal,
        Self::ConfirmDelete,
        Self::FolderCreated,
        Self::FolderUpdated,
        Self::FolderDeleted,
        Self::TagsTitle,
        Self::TagCreatePlaceholder,
        Self::TagCreateAction,
        Self::TagEmpty,
        Self::TagFilter,
        Self::TagRename,
        Self::TagSave,
        Self::TagDelete,
        Self::TagDeleteConfirm,
        Self::TagLoading,
        Self::TagLoadFailed,
        Self::TagCreated,
        Self::TagUpdated,
        Self::TagDeleted,
        Self::TagFilterActive,
        Self::TagsUpdatedNotice,
        Self::SearchPlaceholder,
        Self::SearchAction,
        Self::SearchClear,
        Self::FilterNone,
        Self::ClearFilters,
        Self::SelectedTitle,
        Self::SelectedClose,
        Self::SelectHint,
        Self::PropertiesTitle,
        Self::PropertiesLoading,
        Self::PropertiesFailed,
        Self::PropertiesRetry,
        Self::FieldFilename,
        Self::FieldMime,
        Self::FieldSize,
        Self::FieldSha,
        Self::FieldFolder,
        Self::FieldTags,
        Self::FieldCreated,
        Self::FieldId,
        Self::TagsNone,
        Self::AssetTagsTitle,
        Self::AssetTagsHint,
        Self::AssetTagsClear,
        Self::MoveTitle,
        Self::CopyTitle,
        Self::CopyConflictLabel,
        Self::ConflictRename,
        Self::ConflictFail,
        Self::ConflictOverwrite,
        Self::MoveDone,
        Self::CopyDone,
        Self::OverwriteConfirm,
        Self::OverwriteConfirmAction,
        Self::ActionRunning,
        Self::ActionFailed,
        Self::DownloadAction,
        Self::Downloading,
        Self::DownloadFailed,
        Self::DownloadDone,
        Self::DownloadNativeHint,
        Self::DownloadWebHint,
        Self::DownloadCopyText,
        Self::DownloadCopyBase64,
        Self::DownloadSaveBrowser,
        Self::DownloadTextUnavailable,
        Self::DownloadCopyHint,
        Self::DownloadRetry,
        Self::ThumbnailAction,
        Self::ThumbnailLoading,
        Self::ThumbnailUnsupported,
        Self::ThumbnailFailed,
        Self::ThumbnailReady,
        Self::SharesTitle,
        Self::ShareTtlLabel,
        Self::Ttl1Hour,
        Self::Ttl1Day,
        Self::Ttl7Days,
        Self::Ttl30Days,
        Self::ShareCreateAction,
        Self::ShareCreatedOnce,
        Self::ShareTokenLabel,
        Self::ShareUrlLabel,
        Self::ShareCopyToken,
        Self::ShareCopyUrl,
        Self::SharePublicHint,
        Self::ShareDismiss,
        Self::ShareListEmpty,
        Self::ShareStatusActive,
        Self::ShareStatusExpired,
        Self::ShareStatusRevoked,
        Self::ShareRevoke,
        Self::ShareLoading,
        Self::ShareLoadFailed,
        Self::ShareCreatedNotice,
        Self::ShareRevokedNotice,
        Self::ShareExpiresFormat,
        Self::ShareMediaFormat,
        Self::ShareSelectFirst,
        Self::ProblemFolderNameEmpty,
        Self::ProblemFolderNameTooLong,
        Self::ProblemTagNameEmpty,
        Self::ProblemTagNameTooLong,
        Self::ProblemSearchTooLong,
        Self::ProblemTagsEmpty,
        Self::ProblemNoSelection,
        Self::ProblemNoEditTarget,
    ];
}

const LIBRARY_TEXT: &[(LT, &str, &str, &str)] = &[
    (
        LT::LibraryTitle,
        "媒体库管理",
        "Media library",
        "إدارة مكتبة الوسائط",
    ),
    (LT::Manage, "管理", "Manage", "إدارة"),
    (LT::Retry, "重试", "Retry", "إعادة المحاولة"),
    (LT::Cancel, "取消", "Cancel", "إلغاء"),
    (LT::Refresh, "刷新", "Refresh", "تحديث"),
    (
        LT::RootFolder,
        "根目录（未归档）",
        "Root (unfiled)",
        "الجذر (غير مؤرشفة)",
    ),
    (LT::DestinationRoot, "根目录", "Root", "الجذر"),
    (
        LT::UploadTarget,
        "上传目标：{folder}",
        "Upload target: {folder}",
        "هدف الرفع: {folder}",
    ),
    (LT::FoldersTitle, "文件夹", "Folders", "المجلدات"),
    (LT::FolderAll, "全部文件", "All files", "كل الملفات"),
    (
        LT::FolderEmpty,
        "还没有文件夹",
        "No folders yet",
        "لا توجد مجلدات بعد",
    ),
    (
        LT::FolderCreatePlaceholder,
        "新文件夹名称",
        "New folder name",
        "اسم مجلد جديد",
    ),
    (
        LT::FolderCreateAction,
        "创建文件夹",
        "Create folder",
        "إنشاء مجلد",
    ),
    (
        LT::FolderCreateHint,
        "创建在：{folder}",
        "Create inside: {folder}",
        "الإنشاء داخل: {folder}",
    ),
    (LT::FolderRename, "重命名", "Rename", "إعادة تسمية"),
    (LT::FolderSave, "保存名称", "Save name", "حفظ الاسم"),
    (LT::FolderMove, "移动", "Move", "نقل"),
    (
        LT::FolderMoveHint,
        "选择新的上级文件夹（根目录或具体文件夹）：",
        "Choose the new parent folder (root or a folder):",
        "اختر المجلد الأب الجديد (الجذر أو مجلد):",
    ),
    (
        LT::FolderMoveRoot,
        "移到根目录",
        "Move to root",
        "النقل إلى الجذر",
    ),
    (
        LT::FolderEditCancel,
        "取消编辑",
        "Cancel edit",
        "إلغاء التحرير",
    ),
    (
        LT::FolderDeleteEmpty,
        "删除空文件夹",
        "Delete empty folder",
        "حذف مجلد فارغ",
    ),
    (
        LT::FolderDeleteCascade,
        "级联删除…",
        "Cascade delete…",
        "حذف متسلسل…",
    ),
    (
        LT::FolderLoading,
        "正在加载文件夹…",
        "Loading folders…",
        "جارٍ تحميل المجلدات…",
    ),
    (
        LT::FolderLoadFailed,
        "文件夹加载失败",
        "Failed to load folders",
        "تعذّر تحميل المجلدات",
    ),
    (
        LT::FolderDeleteEmptyConfirm,
        "删除空文件夹“{name}”？若其中仍有资产或子文件夹，服务端会返回 409。",
        "Delete empty folder “{name}”? If it still contains assets or subfolders the server answers 409.",
        "حذف المجلد الفارغ «{name}»؟ إذا كان يحتوي أصولًا أو مجلدات فرعية فستعيد البوابة 409.",
    ),
    (
        LT::FolderDeleteCascadeWarn,
        "级联删除“{name}”会删除该文件夹、全部子文件夹，以及其中的全部媒体资产和真实文件。",
        "Cascade-deleting “{name}” removes the folder, all subfolders, and every media asset and real file inside them.",
        "الحذف المتسلسل لـ «{name}» يزيل المجلد وكل المجلدات الفرعية وكل أصول الوسائط والملفات الحقيقية بداخلها.",
    ),
    (
        LT::FolderDeleteCascadeNext,
        "继续（还需最终确认）",
        "Continue (final confirmation next)",
        "متابعة (يلزم تأكيد أخير)",
    ),
    (
        LT::FolderDeleteCascadeFinal,
        "最后确认：再次确认才会真正级联删除“{name}”及其全部内容，无法撤销。",
        "Final confirmation: only confirming again really cascade-deletes “{name}” and everything inside; it cannot be undone.",
        "التأكيد الأخير: بالتأكيد مرة أخرى فقط يُحذف «{name}» وكل ما بداخله حذفًا متسلسلًا، ولا يمكن التراجع.",
    ),
    (
        LT::ConfirmDelete,
        "确认删除",
        "Confirm delete",
        "تأكيد الحذف",
    ),
    (
        LT::FolderCreated,
        "已创建文件夹“{name}”。",
        "Folder “{name}” created.",
        "تم إنشاء المجلد «{name}».",
    ),
    (
        LT::FolderUpdated,
        "已更新文件夹“{name}”。",
        "Folder “{name}” updated.",
        "تم تحديث المجلد «{name}».",
    ),
    (
        LT::FolderDeleted,
        "已删除文件夹“{name}”，服务端真实删除资产 {deleted} 个。",
        "Folder “{name}” deleted; the server really deleted {deleted} asset(s).",
        "تم حذف المجلد «{name}»، وحذفت البوابة فعليًا {deleted} من الأصول.",
    ),
    (LT::TagsTitle, "标签", "Tags", "الوسوم"),
    (
        LT::TagCreatePlaceholder,
        "新标签名称（可带 #）",
        "New tag name (a leading # is allowed)",
        "اسم وسم جديد (يمكن أن يبدأ بـ #)",
    ),
    (LT::TagCreateAction, "创建标签", "Create tag", "إنشاء وسم"),
    (LT::TagEmpty, "还没有标签", "No tags yet", "لا توجد وسوم بعد"),
    (LT::TagFilter, "筛选", "Filter", "تصفية"),
    (LT::TagRename, "重命名", "Rename", "إعادة تسمية"),
    (LT::TagSave, "保存名称", "Save name", "حفظ الاسم"),
    (LT::TagDelete, "删除", "Delete", "حذف"),
    (
        LT::TagDeleteConfirm,
        "删除标签“{name}”？它会从所有资产上移除，且无法撤销。",
        "Delete tag “{name}”? It is removed from every asset and cannot be undone.",
        "حذف الوسم «{name}»؟ سيُزال من كل الأصول ولا يمكن التراجع.",
    ),
    (
        LT::TagLoading,
        "正在加载标签…",
        "Loading tags…",
        "جارٍ تحميل الوسوم…",
    ),
    (
        LT::TagLoadFailed,
        "标签加载失败",
        "Failed to load tags",
        "تعذّر تحميل الوسوم",
    ),
    (
        LT::TagCreated,
        "已创建标签“{name}”。",
        "Tag “{name}” created.",
        "تم إنشاء الوسم «{name}».",
    ),
    (
        LT::TagUpdated,
        "已更新标签“{name}”。",
        "Tag “{name}” updated.",
        "تم تحديث الوسم «{name}».",
    ),
    (
        LT::TagDeleted,
        "已删除标签“{name}”。",
        "Tag “{name}” deleted.",
        "تم حذف الوسم «{name}».",
    ),
    (
        LT::TagFilterActive,
        "标签筛选：{tag}",
        "Tag filter: {tag}",
        "تصفية الوسم: {tag}",
    ),
    (
        LT::TagsUpdatedNotice,
        "已更新资产标签，当前共 {count} 个。",
        "Asset tags updated; {count} tag(s) now attached.",
        "تم تحديث وسوم الأصل؛ أصبح عدد الوسوم المرفقة {count}.",
    ),
    (
        LT::SearchPlaceholder,
        "按文件名搜索",
        "Search by filename",
        "ابحث باسم الملف",
    ),
    (LT::SearchAction, "搜索", "Search", "بحث"),
    (LT::SearchClear, "清除搜索", "Clear search", "مسح البحث"),
    (LT::FilterNone, "无筛选", "No filters", "بلا تصفية"),
    (
        LT::ClearFilters,
        "清除全部筛选",
        "Clear all filters",
        "مسح كل التصفية",
    ),
    (
        LT::SelectedTitle,
        "当前资产：{filename}",
        "Selected asset: {filename}",
        "الأصل المحدد: {filename}",
    ),
    (
        LT::SelectedClose,
        "关闭管理面板",
        "Close management panel",
        "إغلاق لوحة الإدارة",
    ),
    (
        LT::SelectHint,
        "在媒体行点击“管理”选择资产；可查看属性、移动、复制、设置标签、下载与分享。",
        "Choose “Manage” on a media row to inspect properties, move, copy, tag, download and share it.",
        "اختر «إدارة» في صف الوسائط لعرض الخصائص أو النقل أو النسخ أو الوسم أو التنزيل أو المشاركة.",
    ),
    (LT::PropertiesTitle, "属性", "Properties", "الخصائص"),
    (
        LT::PropertiesLoading,
        "正在读取属性…",
        "Loading properties…",
        "جارٍ تحميل الخصائص…",
    ),
    (
        LT::PropertiesFailed,
        "属性读取失败",
        "Failed to load properties",
        "تعذّر تحميل الخصائص",
    ),
    (
        LT::PropertiesRetry,
        "重新读取属性",
        "Reload properties",
        "إعادة تحميل الخصائص",
    ),
    (LT::FieldFilename, "文件名", "Filename", "اسم الملف"),
    (LT::FieldMime, "MIME 类型", "MIME type", "نوع MIME"),
    (LT::FieldSize, "大小", "Size", "الحجم"),
    (LT::FieldSha, "SHA-256", "SHA-256", "SHA-256"),
    (LT::FieldFolder, "文件夹", "Folder", "المجلد"),
    (LT::FieldTags, "标签", "Tags", "الوسوم"),
    (LT::FieldCreated, "创建时间", "Created", "وقت الإنشاء"),
    (LT::FieldId, "资产 ID", "Asset ID", "معرّف الأصل"),
    (LT::TagsNone, "（无标签）", "(no tags)", "(بلا وسوم)"),
    (LT::AssetTagsTitle, "资产标签", "Asset tags", "وسوم الأصل"),
    (
        LT::AssetTagsHint,
        "点击标签添加到当前资产；再次点击移除。",
        "Click a tag to add it to the selected asset; click it again to remove it.",
        "انقر على وسم لإضافته إلى الأصل المحدد، وانقر مرة أخرى لإزالته.",
    ),
    (
        LT::AssetTagsClear,
        "清空资产标签",
        "Clear asset tags",
        "مسح وسوم الأصل",
    ),
    (
        LT::MoveTitle,
        "移动到文件夹",
        "Move to folder",
        "النقل إلى مجلد",
    ),
    (
        LT::CopyTitle,
        "复制到文件夹",
        "Copy to folder",
        "النسخ إلى مجلد",
    ),
    (
        LT::CopyConflictLabel,
        "同名冲突策略",
        "Same-name conflict policy",
        "سياسة تعارض الاسم نفسه",
    ),
    (
        LT::ConflictRename,
        "自动改名",
        "Rename automatically",
        "إعادة تسمية تلقائية",
    ),
    (LT::ConflictFail, "失败（409）", "Fail (409)", "الفشل (409)"),
    (
        LT::ConflictOverwrite,
        "覆盖同名资产",
        "Overwrite same-name asset",
        "استبدال الأصل المماثل الاسم",
    ),
    (
        LT::MoveDone,
        "已移动“{filename}”到 {folder}。",
        "Moved “{filename}” to {folder}.",
        "نُقل «{filename}» إلى {folder}.",
    ),
    (
        LT::CopyDone,
        "已复制为“{filename}”到 {folder}。",
        "Copied as “{filename}” to {folder}.",
        "نُسخ باسم «{filename}» إلى {folder}.",
    ),
    (
        LT::OverwriteConfirm,
        "覆盖确认：把“{filename}”复制到 {folder} 会先删除该文件夹中同名的资产（若存在），再创建副本；无法撤销。",
        "Overwrite confirmation: copying “{filename}” to {folder} first deletes the same-named asset in that folder (if any) and then creates the copy; this cannot be undone.",
        "تأكيد الاستبدال: نسخ «{filename}» إلى {folder} يحذف أولًا الأصل المماثل الاسم في ذلك المجلد (إن وُجد) ثم ينشئ النسخة؛ ولا يمكن التراجع.",
    ),
    (
        LT::OverwriteConfirmAction,
        "确认覆盖并复制",
        "Confirm overwrite and copy",
        "تأكيد الاستبدال والنسخ",
    ),
    (LT::ActionRunning, "正在处理…", "Working…", "جارٍ التنفيذ…"),
    (
        LT::ActionFailed,
        "操作失败",
        "Operation failed",
        "فشلت العملية",
    ),
    (
        LT::DownloadAction,
        "下载真实内容",
        "Download real content",
        "تنزيل المحتوى الحقيقي",
    ),
    (
        LT::Downloading,
        "正在获取真实字节…",
        "Fetching the real bytes…",
        "جارٍ جلب البايتات الحقيقية…",
    ),
    (
        LT::DownloadFailed,
        "下载失败",
        "Download failed",
        "فشل التنزيل",
    ),
    (
        LT::DownloadDone,
        "已获取真实内容：{filename}（{size} 字节）",
        "Retrieved real content: {filename} ({size} bytes)",
        "تم جلب المحتوى الحقيقي: {filename} ({size} بايت)",
    ),
    (
        LT::DownloadNativeHint,
        "桌面端当前没有保存对话框接线：请复制文本或 Base64 后自行导出文件；页面不会声称已保存到磁盘。",
        "This build has no save-dialog wiring on desktop: copy the text or Base64 and export it yourself; the page never claims a file was saved.",
        "لا يملك سطح المكتب في هذا البناء ربطًا لمربع حوار الحفظ: انسخ النص أو Base64 وصدّر الملف بنفسك؛ ولا تدّعي الصفحة أنها حفظت الملف.",
    ),
    (
        LT::DownloadWebHint,
        "浏览器端会用真实数据 URL 触发下载；也可以复制文本或 Base64。",
        "The browser build triggers a real download from a data URL; you can also copy the text or Base64.",
        "يستخدم إصدار المتصفح عنوان data حقيقيًا لبدء التنزيل؛ ويمكنك أيضًا نسخ النص أو Base64.",
    ),
    (LT::DownloadCopyText, "复制文本", "Copy text", "نسخ النص"),
    (
        LT::DownloadCopyBase64,
        "复制 Base64",
        "Copy Base64",
        "نسخ Base64",
    ),
    (
        LT::DownloadSaveBrowser,
        "保存到浏览器下载",
        "Save via browser download",
        "الحفظ عبر تنزيل المتصفح",
    ),
    (
        LT::DownloadTextUnavailable,
        "该资产不是 UTF-8 text/plain，不能复制为文本。",
        "This asset is not UTF-8 text/plain and cannot be copied as text.",
        "هذا الأصل ليس text/plain بترميز UTF-8 ولا يمكن نسخه كنص.",
    ),
    (
        LT::DownloadCopyHint,
        "复制按钮会把真实内容写入系统剪贴板。",
        "Copy buttons write the real content to the system clipboard.",
        "أزرار النسخ تكتب المحتوى الحقيقي في حافظة النظام.",
    ),
    (
        LT::DownloadRetry,
        "重试下载",
        "Retry download",
        "إعادة محاولة التنزيل",
    ),
    (LT::ThumbnailAction, "缩略图", "Thumbnail", "صورة مصغّرة"),
    (
        LT::ThumbnailLoading,
        "正在请求缩略图…",
        "Requesting thumbnail…",
        "جارٍ طلب الصورة المصغّرة…",
    ),
    (
        LT::ThumbnailUnsupported,
        "服务端不支持缩略图（HTTP 501），不会显示伪造图片。",
        "The server does not support thumbnails (HTTP 501); no fake image is shown.",
        "لا تدعم البوابة الصور المصغّرة (HTTP 501)؛ ولا تُعرض صورة وهمية.",
    ),
    (
        LT::ThumbnailFailed,
        "缩略图请求失败",
        "Thumbnail request failed",
        "فشل طلب الصورة المصغّرة",
    ),
    (
        LT::ThumbnailReady,
        "服务端返回了真实缩略图（{size} 字节）。",
        "The server returned a real thumbnail ({size} bytes).",
        "أعادت البوابة صورة مصغّرة حقيقية ({size} بايت).",
    ),
    (LT::SharesTitle, "分享链接", "Share links", "روابط المشاركة"),
    (LT::ShareTtlLabel, "有效期", "Lifetime", "مدة الصلاحية"),
    (LT::Ttl1Hour, "1 小时", "1 hour", "ساعة واحدة"),
    (LT::Ttl1Day, "1 天", "1 day", "يوم واحد"),
    (LT::Ttl7Days, "7 天", "7 days", "7 أيام"),
    (LT::Ttl30Days, "30 天", "30 days", "30 يومًا"),
    (
        LT::ShareCreateAction,
        "创建只读分享",
        "Create read-only share",
        "إنشاء مشاركة للقراءة فقط",
    ),
    (
        LT::ShareCreatedOnce,
        "分享已创建（下方 token / URL 只显示一次，请立即复制保存）。",
        "Share created (the token / URL below are shown only once; copy and save them now).",
        "تم إنشاء المشاركة (يُعرض الرمز وURL أدناه مرة واحدة فقط؛ انسخهما واحفظهما الآن).",
    ),
    (LT::ShareTokenLabel, "Token", "Token", "الرمز"),
    (
        LT::ShareUrlLabel,
        "公开 URL（相对网关）",
        "Public URL (relative to the gateway)",
        "URL العام (نسبةً إلى البوابة)",
    ),
    (LT::ShareCopyToken, "复制 Token", "Copy token", "نسخ الرمز"),
    (LT::ShareCopyUrl, "复制 URL", "Copy URL", "نسخ URL"),
    (
        LT::SharePublicHint,
        "公开读取：GET /media/s/{token}（无需登录），或 GET /v1/media/share/{token}；撤销、过期或资产被删除后返回 404。",
        "Public read: GET /media/s/{token} (no sign-in) or GET /v1/media/share/{token}; after revocation, expiry or asset deletion it answers 404.",
        "القراءة العامة: GET /media/s/{token} (بلا تسجيل دخول) أو GET /v1/media/share/{token}؛ وبعد الإلغاء أو الانتهاء أو حذف الأصل تعيد 404.",
    ),
    (
        LT::ShareDismiss,
        "我已保存，关闭",
        "Saved it, close",
        "حفظته، إغلاق",
    ),
    (
        LT::ShareListEmpty,
        "还没有分享",
        "No shares yet",
        "لا توجد مشاركات بعد",
    ),
    (LT::ShareStatusActive, "有效", "Active", "نشطة"),
    (LT::ShareStatusExpired, "已过期", "Expired", "منتهية"),
    (LT::ShareStatusRevoked, "已撤销", "Revoked", "ملغاة"),
    (LT::ShareRevoke, "撤销", "Revoke", "إلغاء"),
    (
        LT::ShareLoading,
        "正在加载分享…",
        "Loading shares…",
        "جارٍ تحميل المشاركات…",
    ),
    (
        LT::ShareLoadFailed,
        "分享加载失败",
        "Failed to load shares",
        "تعذّر تحميل المشاركات",
    ),
    (
        LT::ShareCreatedNotice,
        "已创建分享 {id}（只读）。",
        "Created share {id} (read-only).",
        "تم إنشاء المشاركة {id} (للقراءة فقط).",
    ),
    (
        LT::ShareRevokedNotice,
        "已撤销分享 {id}。",
        "Revoked share {id}.",
        "تم إلغاء المشاركة {id}.",
    ),
    (
        LT::ShareExpiresFormat,
        "过期：{time}",
        "Expires: {time}",
        "تنتهي: {time}",
    ),
    (
        LT::ShareMediaFormat,
        "资产：{media_id}",
        "Asset: {media_id}",
        "الأصل: {media_id}",
    ),
    (
        LT::ShareSelectFirst,
        "请先在媒体行点击“管理”选择资产，再创建分享。",
        "Select an asset via “Manage” first, then create a share.",
        "اختر أصلًا عبر «إدارة» أولًا ثم أنشئ مشاركة.",
    ),
    (
        LT::ProblemFolderNameEmpty,
        "文件夹名称不能为空",
        "Folder name must not be empty",
        "اسم المجلد لا يجوز أن يكون فارغًا",
    ),
    (
        LT::ProblemFolderNameTooLong,
        "文件夹名称不能超过 100 个字符",
        "Folder name must be at most 100 characters",
        "اسم المجلد لا يتجاوز 100 حرف",
    ),
    (
        LT::ProblemTagNameEmpty,
        "标签名称不能为空",
        "Tag name must not be empty",
        "اسم الوسم لا يجوز أن يكون فارغًا",
    ),
    (
        LT::ProblemTagNameTooLong,
        "标签名称不能超过 32 个字符",
        "Tag name must be at most 32 characters",
        "اسم الوسم لا يتجاوز 32 حرفًا",
    ),
    (
        LT::ProblemSearchTooLong,
        "搜索关键字不能超过 200 个字符",
        "Search keyword must be at most 200 characters",
        "كلمة البحث لا تتجاوز 200 حرف",
    ),
    (
        LT::ProblemTagsEmpty,
        "请至少选择一个标签",
        "Choose at least one tag",
        "اختر وسمًا واحدًا على الأقل",
    ),
    (
        LT::ProblemNoSelection,
        "请先选择资产",
        "Select an asset first",
        "اختر أصلًا أولًا",
    ),
    (
        LT::ProblemNoEditTarget,
        "请先点击要重命名 / 移动的对象",
        "Choose the folder or tag to rename / move first",
        "اختر المجلد أو الوسم المطلوب لإعادة تسميته أو نقله أولًا",
    ),
];

fn library_text(lang: Lang, key: LT) -> &'static str {
    match LIBRARY_TEXT.iter().find(|(entry, ..)| *entry == key) {
        Some((_, zh, en, ar)) => match lang {
            Lang::ZhCn => zh,
            Lang::EnUs => en,
            Lang::Ar => ar,
        },
        None => "—",
    }
}

fn library_problem_text(lang: Lang, problem: LibraryFormProblem) -> &'static str {
    match problem {
        LibraryFormProblem::FolderNameEmpty => library_text(lang, LT::ProblemFolderNameEmpty),
        LibraryFormProblem::FolderNameTooLong => library_text(lang, LT::ProblemFolderNameTooLong),
        LibraryFormProblem::TagNameEmpty => library_text(lang, LT::ProblemTagNameEmpty),
        LibraryFormProblem::TagNameTooLong => library_text(lang, LT::ProblemTagNameTooLong),
        LibraryFormProblem::SearchTooLong => library_text(lang, LT::ProblemSearchTooLong),
        LibraryFormProblem::TagsEmpty => library_text(lang, LT::ProblemTagsEmpty),
        LibraryFormProblem::NoSelection => library_text(lang, LT::ProblemNoSelection),
        LibraryFormProblem::NoEditTarget => library_text(lang, LT::ProblemNoEditTarget),
    }
}

/// 媒体行"管理"按钮的本地化标签（供 `media.rs` 的 `media_row` 使用）。
pub(super) fn library_manage_label(lang: Lang) -> &'static str {
    library_text(lang, LT::Manage)
}

// ---------------------------------------------------------------------------
// GPUI 页面：异步动作与事件处理
// ---------------------------------------------------------------------------

/// 把一个已校验的 [`PendingAction`] 映射到真实的 [`MediaSource`] 调用，并把结果包装成
/// [`LibraryOutcome`]。页面与无窗口测试共用这一份映射，保证测试覆盖的就是线上路径。
async fn execute_pending(
    source: &dyn MediaSource,
    pending: PendingAction,
) -> Result<LibraryOutcome, ClientError> {
    match pending {
        PendingAction::CreateFolder { name, parent_id } => source
            .create_folder(name, parent_id)
            .await
            .map(|folder| LibraryOutcome::FolderCreated { folder }),
        PendingAction::RenameFolder { folder, name } => source
            .update_folder(folder.id, MediaFolderUpdate::rename(name))
            .await
            .map(|folder| LibraryOutcome::FolderUpdated { folder }),
        PendingAction::MoveFolder { folder, parent_id } => source
            .update_folder(folder.id, MediaFolderUpdate::move_to(parent_id.as_deref()))
            .await
            .map(|folder| LibraryOutcome::FolderUpdated { folder }),
        PendingAction::DeleteFolder { folder, cascade } => source
            .delete_folder(folder.id.clone(), cascade)
            .await
            .map(|deleted| LibraryOutcome::FolderDeleted { folder, deleted }),
        PendingAction::CreateTag { name } => source
            .create_tag(name)
            .await
            .map(|tag| LibraryOutcome::TagCreated { tag }),
        PendingAction::RenameTag { tag, name } => source
            .update_tag(tag.id, name)
            .await
            .map(|tag| LibraryOutcome::TagUpdated { tag }),
        PendingAction::DeleteTag { tag } => source
            .delete_tag(tag.id.clone())
            .await
            .map(|()| LibraryOutcome::TagDeleted { tag }),
        PendingAction::SetMediaTags {
            media_id,
            tags,
            mode,
        } => source
            .set_media_tags(media_id.clone(), tags, mode)
            .await
            .map(|tags| LibraryOutcome::TagsUpdated {
                media_id,
                tags,
                mode,
            }),
        PendingAction::MoveMedia { media, folder_id } => source
            .move_media(media.id, folder_id)
            .await
            .map(|asset| LibraryOutcome::MediaMoved { asset }),
        PendingAction::CopyMedia {
            media,
            folder_id,
            conflict,
        } => source
            .copy_media(media.id, folder_id, conflict)
            .await
            .map(|asset| LibraryOutcome::MediaCopied { asset, conflict }),
        PendingAction::CreateShare { media, ttl_seconds } => source
            .create_share(media.id, ttl_seconds)
            .await
            .map(|created| LibraryOutcome::ShareCreated { created }),
        PendingAction::RevokeShare { share } => source
            .revoke_share(share.id.clone())
            .await
            .map(|()| LibraryOutcome::ShareRevoked { share_id: share.id }),
    }
}

impl MediaPage {
    /// 首次渲染时创建三个库管理输入框（文件夹 / 标签 / 搜索），语言切换时同步占位符。
    pub(super) fn ensure_library_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.folder_input.is_none() {
            let placeholder = library_text(self.lang, LT::FolderCreatePlaceholder);
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
            self.folder_input = Some(input);
        }
        if self.tag_input.is_none() {
            let placeholder = library_text(self.lang, LT::TagCreatePlaceholder);
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
            self.tag_input = Some(input);
        }
        if self.search_input.is_none() {
            let placeholder = library_text(self.lang, LT::SearchPlaceholder);
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
            self.search_input = Some(input);
        }
        if self.library_input_lang != Some(self.lang) {
            if let Some(input) = &self.folder_input {
                input.update(cx, |state, cx| {
                    state.set_placeholder(
                        library_text(self.lang, LT::FolderCreatePlaceholder),
                        window,
                        cx,
                    )
                });
            }
            if let Some(input) = &self.tag_input {
                input.update(cx, |state, cx| {
                    state.set_placeholder(
                        library_text(self.lang, LT::TagCreatePlaceholder),
                        window,
                        cx,
                    )
                });
            }
            if let Some(input) = &self.search_input {
                input.update(cx, |state, cx| {
                    state.set_placeholder(
                        library_text(self.lang, LT::SearchPlaceholder),
                        window,
                        cx,
                    )
                });
            }
            self.library_input_lang = Some(self.lang);
        }
    }

    fn folder_input_text(&self, cx: &App) -> String {
        self.folder_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn tag_input_text(&self, cx: &App) -> String {
        self.tag_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn search_input_text(&self, cx: &App) -> String {
        self.search_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    /// 首次渲染自动加载文件夹 / 标签 / 分享（幂等；任一加载中不重复发起）。
    pub(super) fn ensure_library_loaded(&mut self, cx: &mut Context<Self>) {
        if matches!(self.controller.folders(), LibraryLoad::Idle) {
            self.start_folders(cx);
        }
        if matches!(self.controller.tags(), LibraryLoad::Idle) {
            self.start_tags(cx);
        }
        if matches!(self.controller.shares(), LibraryLoad::Idle) {
            self.start_shares(cx);
        }
    }

    fn start_folders(&mut self, cx: &mut Context<Self>) {
        let Some(epoch) = self.controller.begin_folders() else {
            return;
        };
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .list_folders()
                .await
                .map_err(|error| MediaError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                if let Some(event) = page.controller.apply_folders(epoch, result) {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_tags(&mut self, cx: &mut Context<Self>) {
        let Some(epoch) = self.controller.begin_tags() else {
            return;
        };
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .list_tags()
                .await
                .map_err(|error| MediaError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                if let Some(event) = page.controller.apply_tags(epoch, result) {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_shares(&mut self, cx: &mut Context<Self>) {
        let Some(epoch) = self.controller.begin_shares() else {
            return;
        };
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .list_shares()
                .await
                .map_err(|error| MediaError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                if let Some(event) = page.controller.apply_shares(epoch, result) {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_properties(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(epoch) = self.controller.begin_properties(&id) else {
            return;
        };
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .get_media_properties(id.clone())
                .await
                .map_err(|error| MediaError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                if let Some(event) = page.controller.apply_properties(epoch, &id, result) {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_thumbnail(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(epoch) = self.controller.begin_thumbnail(&id) else {
            return;
        };
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .get_media_thumbnail(id.clone())
                .await
                .map_err(|error| MediaError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                if let Some(event) = page.controller.apply_thumbnail(epoch, &id, result) {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_download(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(epoch) = self.controller.begin_download(&id) else {
            return;
        };
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .download_media(id.clone())
                .await
                .map_err(|error| MediaError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                if let Some(event) = page.controller.apply_download(epoch, &id, result) {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 执行已准备的写操作（`begin_action` 单飞）；成功后按结果刷新相关真实资源。
    fn start_pending(&mut self, cx: &mut Context<Self>) {
        let Some((epoch, pending)) = self.controller.begin_action() else {
            return;
        };
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = execute_pending(source.as_ref(), pending)
                .await
                .map_err(|error| MediaError::from_client(&error));
            let succeeded = result.is_ok();
            let outcome = result.as_ref().ok().cloned();
            let _ = this.update(cx, |page, cx| {
                if let Some(event) = page.controller.apply_action(epoch, result) {
                    cx.emit(event);
                }
                if succeeded && let Some(outcome) = outcome {
                    page.refresh_after_outcome(&outcome, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 写操作成功后重新读取受影响的服务端资源（列表 / 文件夹 / 标签 / 分享 / 属性）。
    fn refresh_after_outcome(&mut self, outcome: &LibraryOutcome, cx: &mut Context<Self>) {
        match outcome {
            LibraryOutcome::FolderCreated { .. }
            | LibraryOutcome::FolderUpdated { .. }
            | LibraryOutcome::FolderDeleted { .. } => {
                self.start_folders(cx);
                self.start_refresh(cx);
            }
            LibraryOutcome::TagCreated { .. }
            | LibraryOutcome::TagUpdated { .. }
            | LibraryOutcome::TagDeleted { .. } => {
                self.start_tags(cx);
                self.start_refresh(cx);
            }
            LibraryOutcome::TagsUpdated { .. } => {
                self.start_tags(cx);
                self.start_refresh(cx);
            }
            LibraryOutcome::MediaMoved { asset } => {
                self.start_refresh(cx);
                if self
                    .controller
                    .selected()
                    .is_some_and(|selected| selected.id == asset.id)
                {
                    self.start_properties(asset.id.clone(), cx);
                }
            }
            LibraryOutcome::MediaCopied { .. } => {
                self.start_refresh(cx);
            }
            LibraryOutcome::ShareCreated { .. } | LibraryOutcome::ShareRevoked { .. } => {
                self.start_shares(cx);
            }
        }
    }

    // ------------------------------------------------------------------ 事件处理

    fn on_library_refresh_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.controller.action_running() {
            return;
        }
        self.start_folders(cx);
        self.start_tags(cx);
        self.start_shares(cx);
        self.start_refresh(cx);
    }

    fn on_folder_filter_click(&mut self, filter: Option<String>, cx: &mut Context<Self>) {
        if *self.controller.list() == MediaLoad::Loading {
            return;
        }
        if self.controller.set_folder_filter(filter.as_deref()) {
            self.start_refresh(cx);
        } else {
            cx.notify();
        }
    }

    fn on_tag_filter_click(&mut self, name: String, cx: &mut Context<Self>) {
        if *self.controller.list() == MediaLoad::Loading {
            return;
        }
        let next = (self.controller.tag_filter() != Some(name.as_str())).then_some(name);
        if self.controller.set_tag_filter(next.as_deref()) {
            self.start_refresh(cx);
        } else {
            cx.notify();
        }
    }

    fn on_search_submit_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if *self.controller.list() == MediaLoad::Loading {
            return;
        }
        let query = self.search_input_text(cx);
        if self.controller.request_search(&query) {
            self.start_refresh(cx);
        } else {
            cx.notify();
        }
    }

    fn on_search_clear_click(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if *self.controller.list() == MediaLoad::Loading {
            return;
        }
        if let Some(input) = &self.search_input {
            input.update(cx, |state, cx| state.set_value("", window, cx));
        }
        if self.controller.set_search_query(None) {
            self.start_refresh(cx);
        } else {
            cx.notify();
        }
    }

    fn on_clear_filters_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if *self.controller.list() == MediaLoad::Loading {
            return;
        }
        if self.controller.clear_filters() {
            self.start_refresh(cx);
        } else {
            cx.notify();
        }
    }

    fn on_folder_submit_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let name = self.folder_input_text(cx);
        let renaming = matches!(self.controller.folder_edit(), Some(FolderEdit::Rename(_)));
        let accepted = if renaming {
            self.controller.request_rename_folder(&name)
        } else {
            let parent = self.controller.upload_folder();
            self.controller
                .request_create_folder(&name, parent.as_deref())
        };
        if accepted {
            self.start_pending(cx);
        } else {
            cx.notify();
        }
    }

    fn on_folder_edit_cancel_click(
        &mut self,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.controller.cancel_folder_edit() {
            cx.notify();
        }
    }

    fn on_folder_rename_click(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let folder = self
            .controller
            .folders()
            .ready()
            .and_then(|items| items.iter().find(|folder| folder.id == id).cloned());
        let Some(folder) = folder else {
            return;
        };
        let name = folder.name.clone();
        if !self.controller.begin_folder_rename(folder) {
            return;
        }
        if let Some(input) = &self.folder_input {
            input.update(cx, |state, cx| state.set_value(name, window, cx));
        }
        cx.notify();
    }

    fn on_folder_move_click(&mut self, id: String, cx: &mut Context<Self>) {
        let folder = self
            .controller
            .folders()
            .ready()
            .and_then(|items| items.iter().find(|folder| folder.id == id).cloned());
        if let Some(folder) = folder
            && self.controller.begin_folder_move(folder)
        {
            cx.notify();
        }
    }

    fn on_folder_move_dest_click(&mut self, parent_id: Option<String>, cx: &mut Context<Self>) {
        if self.controller.request_move_folder(parent_id.as_deref()) {
            self.start_pending(cx);
        } else {
            cx.notify();
        }
    }

    fn on_folder_delete_click(&mut self, id: String, cascade: bool, cx: &mut Context<Self>) {
        let folder = self
            .controller
            .folders()
            .ready()
            .and_then(|items| items.iter().find(|folder| folder.id == id).cloned());
        if let Some(folder) = folder
            && self.controller.request_delete_folder(folder, cascade)
        {
            cx.notify();
        }
    }

    fn on_tag_submit_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let name = self.tag_input_text(cx);
        let renaming = matches!(self.controller.tag_edit(), Some(TagEdit::Rename(_)));
        let accepted = if renaming {
            self.controller.request_rename_tag(&name)
        } else {
            self.controller.request_create_tag(&name)
        };
        if accepted {
            self.start_pending(cx);
        } else {
            cx.notify();
        }
    }

    fn on_tag_edit_cancel_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.controller.cancel_tag_edit() {
            cx.notify();
        }
    }

    fn on_tag_rename_click(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let tag = self
            .controller
            .tags()
            .ready()
            .and_then(|items| items.iter().find(|tag| tag.id == id).cloned());
        let Some(tag) = tag else {
            return;
        };
        let name = tag.name.clone();
        if !self.controller.begin_tag_rename(tag) {
            return;
        }
        if let Some(input) = &self.tag_input {
            input.update(cx, |state, cx| state.set_value(name, window, cx));
        }
        cx.notify();
    }

    fn on_tag_delete_click(&mut self, id: String, cx: &mut Context<Self>) {
        let tag = self
            .controller
            .tags()
            .ready()
            .and_then(|items| items.iter().find(|tag| tag.id == id).cloned());
        if let Some(tag) = tag
            && self.controller.request_delete_tag(tag)
        {
            cx.notify();
        }
    }

    fn on_confirm_next_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.controller.advance_cascade_confirm() {
            cx.notify();
        }
    }

    fn on_confirm_accept_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.controller.confirm_current() {
            self.start_pending(cx);
        } else {
            cx.notify();
        }
    }

    fn on_confirm_cancel_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.controller.cancel_confirm() {
            cx.notify();
        }
    }

    pub(super) fn on_manage_click(&mut self, asset: MediaAsset, cx: &mut Context<Self>) {
        if !self.controller.select_media(asset.clone()) {
            return;
        }
        self.start_properties(asset.id, cx);
        cx.notify();
    }

    fn on_selected_close_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.controller.clear_selection();
        cx.notify();
    }

    fn on_properties_retry_click(&mut self, id: String, cx: &mut Context<Self>) {
        self.start_properties(id, cx);
    }

    fn on_asset_tag_toggle_click(&mut self, name: String, active: bool, cx: &mut Context<Self>) {
        let mode = if active {
            MediaTagMode::Remove
        } else {
            MediaTagMode::Add
        };
        if self.controller.request_set_selected_tags(vec![name], mode) {
            self.start_pending(cx);
        } else {
            cx.notify();
        }
    }

    fn on_asset_tags_clear_click(
        &mut self,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .controller
            .request_set_selected_tags(Vec::new(), MediaTagMode::Set)
        {
            self.start_pending(cx);
        } else {
            cx.notify();
        }
    }

    fn on_move_media_click(&mut self, folder_id: Option<String>, cx: &mut Context<Self>) {
        if self.controller.request_move_selected(folder_id.as_deref()) {
            self.start_pending(cx);
        } else {
            cx.notify();
        }
    }

    fn on_copy_conflict_click(&mut self, conflict: MediaCopyConflict, cx: &mut Context<Self>) {
        if self.controller.set_copy_conflict(conflict) {
            cx.notify();
        }
    }

    fn on_copy_media_click(&mut self, folder_id: Option<String>, cx: &mut Context<Self>) {
        let conflict = self.controller.copy_conflict();
        if self
            .controller
            .request_copy_selected(folder_id.as_deref(), conflict)
        {
            self.start_pending(cx);
        } else {
            cx.notify();
        }
    }

    fn on_download_click(&mut self, id: String, cx: &mut Context<Self>) {
        self.start_download(id, cx);
    }

    fn on_thumbnail_click(&mut self, id: String, cx: &mut Context<Self>) {
        self.start_thumbnail(id, cx);
    }

    fn on_copy_download_text_click(
        &mut self,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let payload = match self.controller.download() {
            DownloadPhase::Ready(download) => download.text().map(str::to_owned),
            _ => None,
        };
        if let Some(payload) = payload {
            cx.write_to_clipboard(ClipboardItem::new_string(payload));
        }
    }

    fn on_copy_download_base64_click(
        &mut self,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let payload = match self.controller.download() {
            DownloadPhase::Ready(download) => Some(download.base64()),
            _ => None,
        };
        if let Some(payload) = payload {
            cx.write_to_clipboard(ClipboardItem::new_string(payload));
        }
    }

    /// Web：用真实 `data:` URL + `<a download>` 触发浏览器下载真实字节。
    #[cfg(target_arch = "wasm32")]
    fn on_download_browser_click(
        &mut self,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let DownloadPhase::Ready(download) = self.controller.download() {
            browser_download(&download.data_url(), &download.asset.filename);
        }
        cx.notify();
    }

    fn on_share_ttl_click(&mut self, seconds: u64, cx: &mut Context<Self>) {
        if self.controller.set_share_ttl(seconds) {
            cx.notify();
        }
    }

    fn on_share_create_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.controller.request_create_share() {
            self.start_pending(cx);
        } else {
            cx.notify();
        }
    }

    fn on_share_dismiss_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.controller.dismiss_share_created() {
            cx.notify();
        }
    }

    fn on_share_copy_token_click(
        &mut self,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let payload = self
            .controller
            .share_created()
            .map(|created| created.token.clone());
        if let Some(payload) = payload {
            cx.write_to_clipboard(ClipboardItem::new_string(payload));
        }
    }

    fn on_share_copy_url_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let payload = self
            .controller
            .share_created()
            .map(|created| created.url.clone());
        if let Some(payload) = payload {
            cx.write_to_clipboard(ClipboardItem::new_string(payload));
        }
    }

    fn on_share_revoke_click(&mut self, id: String, cx: &mut Context<Self>) {
        let share = self
            .controller
            .shares()
            .ready()
            .and_then(|items| items.iter().find(|share| share.id == id).cloned());
        if let Some(share) = share
            && self.controller.request_revoke_share(share)
        {
            self.start_pending(cx);
        } else {
            cx.notify();
        }
    }

    fn on_action_dismiss_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.controller.dismiss_action() {
            cx.notify();
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn browser_download(data_url: &str, filename: &str) {
    use wasm_bindgen::JsCast as _;
    use web_sys::HtmlElement;

    let Some(window) = web_sys::window() else {
        return;
    };
    let Some(document) = window.document() else {
        return;
    };
    let Some(body) = document.body() else {
        return;
    };
    let Ok(element) = document.create_element("a") else {
        return;
    };
    let Ok(anchor) = element.dyn_into::<HtmlElement>() else {
        return;
    };
    let _ = anchor.set_attribute("href", data_url);
    let _ = anchor.set_attribute("download", filename);
    let _ = anchor.set_attribute("style", "display:none");
    let _ = body.append_child(&anchor);
    anchor.click();
    let _ = body.remove_child(&anchor);
}

// ---------------------------------------------------------------------------
// GPUI 渲染
// ---------------------------------------------------------------------------

fn now_unix_ms() -> i64 {
    #[cfg(target_arch = "wasm32")]
    {
        js_sys::Date::now() as i64
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as i64)
            .unwrap_or(0)
    }
}

impl MediaPage {
    fn library_heading(
        palette: Palette,
        cx: &mut Context<Self>,
        icon: IconKind,
        title: &str,
    ) -> Div {
        div()
            .flex_row_dir(cx)
            .items_center()
            .min_w_0()
            .gap(px(DSH_SPACE_8))
            .child(
                Icon::new(icon)
                    .size(16.0)
                    .color(color(palette.label.secondary)),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_BASE_16_STRONG,
                )
                .child(title.to_owned()),
            )
    }

    fn library_small(palette: Palette, message: impl Into<SharedString>) -> Div {
        let message: SharedString = message.into();
        apply_type(
            div()
                .w_full()
                .min_w_0()
                .whitespace_normal()
                .text_color(color(palette.label.secondary)),
            DSH_TYPE_SMALL,
        )
        .child(message)
    }

    fn library_loading_row(palette: Palette, cx: &mut Context<Self>, message: &str) -> Div {
        div()
            .flex_row_dir(cx)
            .items_center()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_6))
            .child(
                Icon::new(IconKind::Spinner)
                    .size(14.0)
                    .color(color(palette.label.tertiary)),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(message.to_owned()),
            )
    }

    /// 媒体库管理区的整块渲染：文件夹 / 标签卡、当前资产面板、分享卡。
    pub(super) fn library_view(
        &self,
        palette: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let refresh = Button::outline("media-library-refresh", palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Refresh)
            .label(library_text(lang, LT::Refresh))
            .accessibility_id("media.library.refresh")
            .disabled(self.controller.action_running())
            .on_click(cx.listener(Self::on_library_refresh_click));
        let header = div()
            .flex_row_dir(cx)
            .items_center()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_8))
            .child(Self::library_heading(
                palette,
                cx,
                IconKind::FolderOpen,
                library_text(lang, LT::LibraryTitle),
            ))
            .child(refresh.into_any_element());
        let mut card = Self::card(palette)
            .p(px(DSH_SPACE_16))
            .gap(px(DSH_SPACE_12))
            .child(header)
            .child(self.folders_section(palette, lang, cx))
            .child(
                div()
                    .w_full()
                    .h(px(DSH_HAIRLINE_WIDTH))
                    .bg(color(palette.border.l1)),
            )
            .child(self.tags_section(palette, lang, cx));
        if let Some(problem) = self.controller.form_problem() {
            card = card.child(Self::notice_row(
                palette,
                cx,
                library_problem_text(lang, problem),
                IconKind::CircleAlert,
                palette.accessible.warning,
            ));
        }
        if let Some(panel) = self.confirm_panel(palette, lang, cx) {
            card = card.child(panel);
        }
        if let Some(notice) = self.action_notice(palette, lang, cx) {
            card = card.child(notice);
        }
        let mut root = div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_16))
            .child(card.into_any_element());
        if let Some(panel) = self.selected_panel(palette, lang, cx) {
            root = root.child(panel);
        }
        root.child(self.shares_section(palette, lang, cx))
            .into_any_element()
    }

    fn folders_section(&self, palette: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.controller.action_running();
        let active_filter = self.controller.folder_filter().map(str::to_owned);
        let mut nav = div()
            .flex_row_dir(cx)
            .items_center()
            .flex_wrap()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_6))
            .child(
                Pill::new(
                    "media-folder-all",
                    palette,
                    library_text(lang, LT::FolderAll),
                )
                .icon(IconKind::FolderOpen)
                .active(active_filter.is_none())
                .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                    this.on_folder_filter_click(None, cx)
                }))
                .into_any_element(),
            )
            .child(
                Pill::new(
                    "media-folder-root",
                    palette,
                    library_text(lang, LT::RootFolder),
                )
                .icon(IconKind::Folder)
                .active(active_filter.as_deref() == Some("root"))
                .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                    this.on_folder_filter_click(Some("root".to_owned()), cx)
                }))
                .into_any_element(),
            );
        let mut section = div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_8))
            .child(Self::library_heading(
                palette,
                cx,
                IconKind::Folder,
                library_text(lang, LT::FoldersTitle),
            ));
        match self.controller.folders() {
            LibraryLoad::Idle | LibraryLoad::Loading => {
                section = section.child(Self::library_loading_row(
                    palette,
                    cx,
                    library_text(lang, LT::FolderLoading),
                ));
            }
            LibraryLoad::Failed(error) => {
                let retry = Button::outline("media-folders-retry", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Refresh)
                    .label(library_text(lang, LT::Retry))
                    .accessibility_id("media.folders.retry")
                    .on_click(
                        cx.listener(|this, _: &ClickEvent, _window, cx| this.start_folders(cx)),
                    );
                section = section
                    .child(Self::notice_row(
                        palette,
                        cx,
                        format!(
                            "{}: {}",
                            library_text(lang, LT::FolderLoadFailed),
                            error_text(lang, error)
                        ),
                        IconKind::CircleAlert,
                        palette.accessible.error,
                    ))
                    .child(retry.into_any_element());
            }
            LibraryLoad::Ready(folders) => {
                for folder in folders {
                    let id = folder.id.clone();
                    nav = nav.child(
                        Pill::new(
                            format!("media-folder-pill-{}", folder.id),
                            palette,
                            self.controller.folder_path_names(&folder.id).join(" / "),
                        )
                        .icon(IconKind::Folder)
                        .active(active_filter.as_deref() == Some(folder.id.as_str()))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                            this.on_folder_filter_click(Some(id.clone()), cx)
                        }))
                        .into_any_element(),
                    );
                }
            }
        }
        section = section.child(nav);

        let renaming = matches!(self.controller.folder_edit(), Some(FolderEdit::Rename(_)));
        let submit_label = if renaming {
            library_text(lang, LT::FolderSave)
        } else {
            library_text(lang, LT::FolderCreateAction)
        };
        let submit_icon = if renaming {
            IconKind::Check
        } else {
            IconKind::Plus
        };
        let submit = Button::primary("media-folder-submit", palette)
            .size(ButtonSize::Sm)
            .icon(submit_icon)
            .label(submit_label)
            .accessibility_id("media.folder.submit")
            .disabled(busy)
            .on_click(cx.listener(Self::on_folder_submit_click));
        let cancel_edit = Button::ghost("media-folder-edit-cancel", palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Close)
            .label(library_text(lang, LT::FolderEditCancel))
            .accessibility_id("media.folder.edit.cancel")
            .disabled(busy)
            .on_click(cx.listener(Self::on_folder_edit_cancel_click));
        let input_slot: AnyElement = match &self.folder_input {
            Some(input) => div()
                .w_full()
                .min_w_0()
                .child(
                    InputField::new(input, palette)
                        .disabled(busy)
                        .aria_label(library_text(lang, LT::FolderCreatePlaceholder))
                        .accessibility_id("media.folder.input"),
                )
                .into_any_element(),
            None => div().w_full().into_any_element(),
        };
        let mut input_row = div()
            .flex_row_dir(cx)
            .items_center()
            .flex_wrap()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_8))
            .child(div().flex_1().min_w_0().child(input_slot))
            .child(submit.into_any_element());
        if renaming {
            input_row = input_row.child(cancel_edit.into_any_element());
        }
        let mut create_block = div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_6))
            .child(input_row);
        if !renaming {
            let parent = self.controller.upload_folder();
            let parent_label = self.controller.folder_label(parent.as_deref(), lang);
            create_block = create_block.child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_MICRO,
                )
                .child(library_text(lang, LT::FolderCreateHint).replace("{folder}", &parent_label)),
            );
        }
        section = section.child(create_block);

        if let LibraryLoad::Ready(folders) = self.controller.folders() {
            if folders.is_empty() {
                section = section.child(Self::library_small(
                    palette,
                    library_text(lang, LT::FolderEmpty),
                ));
            } else {
                let mut rows = div().v_flex().w_full().min_w_0().gap(px(DSH_SPACE_6));
                for (index, folder) in folders.iter().enumerate() {
                    let label = self.controller.folder_path_names(&folder.id).join(" / ");
                    let rename_id = folder.id.clone();
                    let move_id = folder.id.clone();
                    let empty_id = folder.id.clone();
                    let cascade_id = folder.id.clone();
                    let rename = Button::outline(format!("media-folder-rename-{index}"), palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::Pen)
                        .label(library_text(lang, LT::FolderRename))
                        .accessibility_id(format!("media.folder.rename.{index}"))
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            this.on_folder_rename_click(rename_id.clone(), window, cx)
                        }));
                    let move_button =
                        Button::outline(format!("media-folder-move-{index}"), palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Folder)
                            .label(library_text(lang, LT::FolderMove))
                            .accessibility_id(format!("media.folder.move.{index}"))
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                                this.on_folder_move_click(move_id.clone(), cx)
                            }));
                    let delete_empty =
                        Button::ghost(format!("media-folder-delete-empty-{index}"), palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Trash)
                            .label(library_text(lang, LT::FolderDeleteEmpty))
                            .accessibility_id(format!("media.folder.delete-empty.{index}"))
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                                this.on_folder_delete_click(empty_id.clone(), false, cx)
                            }));
                    let delete_cascade =
                        Button::ghost(format!("media-folder-delete-cascade-{index}"), palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Trash)
                            .label(library_text(lang, LT::FolderDeleteCascade))
                            .accessibility_id(format!("media.folder.delete-cascade.{index}"))
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                                this.on_folder_delete_click(cascade_id.clone(), true, cx)
                            }));
                    rows = rows.child(
                        div()
                            .flex_row_dir(cx)
                            .items_center()
                            .flex_wrap()
                            .w_full()
                            .min_w_0()
                            .gap(px(DSH_SPACE_8))
                            .child(
                                Icon::new(IconKind::Folder)
                                    .size(14.0)
                                    .color(color(palette.label.secondary)),
                            )
                            .child(
                                apply_type(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .whitespace_normal()
                                        .text_color(color(palette.label.primary)),
                                    DSH_TYPE_CONTROL,
                                )
                                .child(label),
                            )
                            .child(rename.into_any_element())
                            .child(move_button.into_any_element())
                            .child(delete_empty.into_any_element())
                            .child(delete_cascade.into_any_element()),
                    );
                }
                section = section.child(rows);
            }
        }

        if let Some(FolderEdit::Move(folder)) = self.controller.folder_edit() {
            let moving_id = folder.id.clone();
            let mut destinations = div()
                .flex_row_dir(cx)
                .items_center()
                .flex_wrap()
                .w_full()
                .min_w_0()
                .gap(px(DSH_SPACE_6))
                .child(
                    Button::outline("media-folder-move-root", palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::Folder)
                        .label(library_text(lang, LT::FolderMoveRoot))
                        .accessibility_id("media.folder.move.root")
                        .disabled(busy)
                        .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                            this.on_folder_move_dest_click(None, cx)
                        }))
                        .into_any_element(),
                );
            if let LibraryLoad::Ready(folders) = self.controller.folders() {
                for (index, candidate) in folders.iter().enumerate() {
                    if candidate.id == moving_id {
                        continue;
                    }
                    let label = self.controller.folder_path_names(&candidate.id).join(" / ");
                    let target = candidate.id.clone();
                    destinations = destinations.child(
                        Button::outline(format!("media-folder-move-dest-{index}"), palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Folder)
                            .label(label)
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                                this.on_folder_move_dest_click(Some(target.clone()), cx)
                            }))
                            .into_any_element(),
                    );
                }
            }
            section = section
                .child(Self::library_small(
                    palette,
                    library_text(lang, LT::FolderMoveHint),
                ))
                .child(destinations);
        }
        section.into_any_element()
    }

    fn tags_section(&self, palette: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.controller.action_running();
        let active_tag = self.controller.tag_filter().map(str::to_owned);
        let mut section = div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_8))
            .child(Self::library_heading(
                palette,
                cx,
                IconKind::BookOpen,
                library_text(lang, LT::TagsTitle),
            ));
        match self.controller.tags() {
            LibraryLoad::Idle | LibraryLoad::Loading => {
                section = section.child(Self::library_loading_row(
                    palette,
                    cx,
                    library_text(lang, LT::TagLoading),
                ));
            }
            LibraryLoad::Failed(error) => {
                let retry = Button::outline("media-tags-retry", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Refresh)
                    .label(library_text(lang, LT::Retry))
                    .accessibility_id("media.tags.retry")
                    .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| this.start_tags(cx)));
                section = section
                    .child(Self::notice_row(
                        palette,
                        cx,
                        format!(
                            "{}: {}",
                            library_text(lang, LT::TagLoadFailed),
                            error_text(lang, error)
                        ),
                        IconKind::CircleAlert,
                        palette.accessible.error,
                    ))
                    .child(retry.into_any_element());
            }
            LibraryLoad::Ready(tags) => {
                if tags.is_empty() {
                    section = section.child(Self::library_small(
                        palette,
                        library_text(lang, LT::TagEmpty),
                    ));
                } else {
                    let mut pills = div()
                        .flex_row_dir(cx)
                        .items_center()
                        .flex_wrap()
                        .w_full()
                        .min_w_0()
                        .gap(px(DSH_SPACE_6));
                    for (index, tag) in tags.iter().enumerate() {
                        let name = tag.name.clone();
                        pills = pills.child(
                            Pill::new(format!("media-tag-pill-{index}"), palette, tag.name.clone())
                                .icon(IconKind::BookOpen)
                                .active(active_tag.as_deref() == Some(tag.name.as_str()))
                                .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                                    this.on_tag_filter_click(name.clone(), cx)
                                }))
                                .into_any_element(),
                        );
                    }
                    let mut rows = div().v_flex().w_full().min_w_0().gap(px(DSH_SPACE_6));
                    for (index, tag) in tags.iter().enumerate() {
                        let rename_id = tag.id.clone();
                        let delete_id = tag.id.clone();
                        let rename = Button::outline(format!("media-tag-rename-{index}"), palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Pen)
                            .label(library_text(lang, LT::TagRename))
                            .accessibility_id(format!("media.tag.rename.{index}"))
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                this.on_tag_rename_click(rename_id.clone(), window, cx)
                            }));
                        let delete = Button::ghost(format!("media-tag-delete-{index}"), palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Trash)
                            .label(library_text(lang, LT::TagDelete))
                            .accessibility_id(format!("media.tag.delete.{index}"))
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                                this.on_tag_delete_click(delete_id.clone(), cx)
                            }));
                        rows = rows.child(
                            div()
                                .flex_row_dir(cx)
                                .items_center()
                                .flex_wrap()
                                .w_full()
                                .min_w_0()
                                .gap(px(DSH_SPACE_8))
                                .child(
                                    Icon::new(IconKind::BookOpen)
                                        .size(14.0)
                                        .color(color(palette.label.secondary)),
                                )
                                .child(
                                    apply_type(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .whitespace_normal()
                                            .text_color(color(palette.label.primary)),
                                        DSH_TYPE_CONTROL,
                                    )
                                    .child(format!("#{}", tag.name)),
                                )
                                .child(rename.into_any_element())
                                .child(delete.into_any_element()),
                        );
                    }
                    section = section.child(pills).child(rows);
                }
            }
        }

        let renaming = matches!(self.controller.tag_edit(), Some(TagEdit::Rename(_)));
        let submit_label = if renaming {
            library_text(lang, LT::TagSave)
        } else {
            library_text(lang, LT::TagCreateAction)
        };
        let submit_icon = if renaming {
            IconKind::Check
        } else {
            IconKind::Plus
        };
        let submit = Button::primary("media-tag-submit", palette)
            .size(ButtonSize::Sm)
            .icon(submit_icon)
            .label(submit_label)
            .accessibility_id("media.tag.submit")
            .disabled(busy)
            .on_click(cx.listener(Self::on_tag_submit_click));
        let cancel_edit = Button::ghost("media-tag-edit-cancel", palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Close)
            .label(library_text(lang, LT::FolderEditCancel))
            .accessibility_id("media.tag.edit.cancel")
            .disabled(busy)
            .on_click(cx.listener(Self::on_tag_edit_cancel_click));
        let input_slot: AnyElement = match &self.tag_input {
            Some(input) => div()
                .w_full()
                .min_w_0()
                .child(
                    InputField::new(input, palette)
                        .disabled(busy)
                        .aria_label(library_text(lang, LT::TagCreatePlaceholder))
                        .accessibility_id("media.tag.input"),
                )
                .into_any_element(),
            None => div().w_full().into_any_element(),
        };
        let mut input_row = div()
            .flex_row_dir(cx)
            .items_center()
            .flex_wrap()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_8))
            .child(div().flex_1().min_w_0().child(input_slot))
            .child(submit.into_any_element());
        if renaming {
            input_row = input_row.child(cancel_edit.into_any_element());
        }
        section.child(input_row).into_any_element()
    }

    fn confirm_panel(
        &self,
        palette: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (message, primary_label, primary_icon, advance) =
            match self.controller.confirm().clone() {
                LibraryConfirm::None => return None,
                LibraryConfirm::DeleteFolderEmpty { folder } => (
                    library_text(lang, LT::FolderDeleteEmptyConfirm)
                        .replace("{name}", &folder.name),
                    library_text(lang, LT::ConfirmDelete),
                    IconKind::Trash,
                    false,
                ),
                LibraryConfirm::DeleteFolderCascadeWarn { folder } => (
                    library_text(lang, LT::FolderDeleteCascadeWarn).replace("{name}", &folder.name),
                    library_text(lang, LT::FolderDeleteCascadeNext),
                    IconKind::TriangleAlert,
                    true,
                ),
                LibraryConfirm::DeleteFolderCascadeFinal { folder } => (
                    library_text(lang, LT::FolderDeleteCascadeFinal)
                        .replace("{name}", &folder.name),
                    library_text(lang, LT::ConfirmDelete),
                    IconKind::Trash,
                    false,
                ),
                LibraryConfirm::OverwriteCopy { media, folder_id } => {
                    let folder = self.controller.folder_label(folder_id.as_deref(), lang);
                    (
                        library_text(lang, LT::OverwriteConfirm)
                            .replace("{filename}", &media.filename)
                            .replace("{folder}", &folder),
                        library_text(lang, LT::OverwriteConfirmAction),
                        IconKind::Check,
                        false,
                    )
                }
                LibraryConfirm::DeleteTag { tag } => (
                    library_text(lang, LT::TagDeleteConfirm).replace("{name}", &tag.name),
                    library_text(lang, LT::TagDelete),
                    IconKind::Trash,
                    false,
                ),
            };
        let primary = if advance {
            Button::danger("media-confirm-next", palette)
                .size(ButtonSize::Sm)
                .icon(primary_icon)
                .label(primary_label)
                .accessibility_id("media.confirm.next")
                .on_click(cx.listener(Self::on_confirm_next_click))
        } else {
            Button::danger("media-confirm-accept", palette)
                .size(ButtonSize::Sm)
                .icon(primary_icon)
                .label(primary_label)
                .accessibility_id("media.confirm.accept")
                .on_click(cx.listener(Self::on_confirm_accept_click))
        };
        let cancel = Button::ghost("media-confirm-cancel", palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Close)
            .label(library_text(lang, LT::Cancel))
            .accessibility_id("media.confirm.cancel")
            .on_click(cx.listener(Self::on_confirm_cancel_click));
        Some(
            div()
                .v_flex()
                .w_full()
                .min_w_0()
                .gap(px(DSH_SPACE_8))
                .p(px(DSH_SPACE_10))
                .rounded(px(DSH_RADIUS_LG))
                .border(px(DSH_HAIRLINE_WIDTH))
                .border_color(color(palette.border.l2))
                .bg(color(palette.bg.layer_2))
                .child(
                    apply_type(
                        div()
                            .w_full()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.accessible.error)),
                        DSH_TYPE_SMALL_STRONG,
                    )
                    .child(message),
                )
                .child(
                    div()
                        .flex_row_dir(cx)
                        .items_center()
                        .flex_wrap()
                        .gap(px(DSH_SPACE_8))
                        .child(primary.into_any_element())
                        .child(cancel.into_any_element()),
                )
                .into_any_element(),
        )
    }

    fn action_dismiss_button(palette: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        Button::ghost("media-action-dismiss", palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Close)
            .label(library_text(lang, LT::Cancel))
            .accessibility_id("media.action.dismiss")
            .on_click(cx.listener(Self::on_action_dismiss_click))
            .into_any_element()
    }

    fn action_notice(
        &self,
        palette: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        match self.controller.action() {
            LibraryActionPhase::Idle => None,
            LibraryActionPhase::Running(_) => Some(
                Self::library_loading_row(palette, cx, library_text(lang, LT::ActionRunning))
                    .into_any_element(),
            ),
            LibraryActionPhase::Failed { error, .. } => Some(
                div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_6))
                    .child(Self::notice_row(
                        palette,
                        cx,
                        format!(
                            "{}: {}",
                            library_text(lang, LT::ActionFailed),
                            error_text(lang, error)
                        ),
                        IconKind::CircleAlert,
                        palette.accessible.error,
                    ))
                    .child(Self::action_dismiss_button(palette, lang, cx))
                    .into_any_element(),
            ),
            LibraryActionPhase::Done(outcome) => Some(
                div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_6))
                    .child(Self::notice_row(
                        palette,
                        cx,
                        self.outcome_text(lang, outcome),
                        IconKind::CircleCheck,
                        palette.accessible.success,
                    ))
                    .child(Self::action_dismiss_button(palette, lang, cx))
                    .into_any_element(),
            ),
        }
    }

    fn outcome_text(&self, lang: Lang, outcome: &LibraryOutcome) -> String {
        match outcome {
            LibraryOutcome::FolderCreated { folder } => {
                library_text(lang, LT::FolderCreated).replace("{name}", &folder.name)
            }
            LibraryOutcome::FolderUpdated { folder } => {
                library_text(lang, LT::FolderUpdated).replace("{name}", &folder.name)
            }
            LibraryOutcome::FolderDeleted { folder, deleted } => {
                library_text(lang, LT::FolderDeleted)
                    .replace("{name}", &folder.name)
                    .replace("{deleted}", &deleted.deleted_media.to_string())
            }
            LibraryOutcome::TagCreated { tag } => {
                library_text(lang, LT::TagCreated).replace("{name}", &tag.name)
            }
            LibraryOutcome::TagUpdated { tag } => {
                library_text(lang, LT::TagUpdated).replace("{name}", &tag.name)
            }
            LibraryOutcome::TagDeleted { tag } => {
                library_text(lang, LT::TagDeleted).replace("{name}", &tag.name)
            }
            LibraryOutcome::TagsUpdated { tags, .. } => library_text(lang, LT::TagsUpdatedNotice)
                .replace("{count}", &tags.len().to_string()),
            LibraryOutcome::MediaMoved { asset } => library_text(lang, LT::MoveDone)
                .replace("{filename}", &asset.filename)
                .replace(
                    "{folder}",
                    &self
                        .controller
                        .folder_label(asset.folder_id.as_deref(), lang),
                ),
            LibraryOutcome::MediaCopied { asset, .. } => library_text(lang, LT::CopyDone)
                .replace("{filename}", &asset.filename)
                .replace(
                    "{folder}",
                    &self
                        .controller
                        .folder_label(asset.folder_id.as_deref(), lang),
                ),
            LibraryOutcome::ShareCreated { created } => {
                library_text(lang, LT::ShareCreatedNotice).replace("{id}", &created.share.id)
            }
            LibraryOutcome::ShareRevoked { share_id } => {
                library_text(lang, LT::ShareRevokedNotice).replace("{id}", share_id)
            }
        }
    }

    fn selected_panel(
        &self,
        palette: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let asset = self.controller.selected()?.clone();
        let asset_id = asset.id.clone();
        let busy = self.controller.action_running();
        let close = Button::ghost("media-selected-close", palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Close)
            .label(library_text(lang, LT::SelectedClose))
            .accessibility_id("media.selected.close")
            .on_click(cx.listener(Self::on_selected_close_click));
        let mut card = Self::card(palette)
            .p(px(DSH_SPACE_16))
            .gap(px(DSH_SPACE_10))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_8))
                    .child(Self::library_heading(
                        palette,
                        cx,
                        IconKind::Settings,
                        &library_text(lang, LT::SelectedTitle)
                            .replace("{filename}", &asset.filename),
                    ))
                    .child(close.into_any_element()),
            );

        // ---- 属性
        let mut props_block = div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_6))
            .child(
                apply_type(
                    div().text_color(color(palette.label.secondary)),
                    DSH_TYPE_MICRO_STRONG,
                )
                .child(library_text(lang, LT::PropertiesTitle)),
            );
        let retry_id = asset_id.clone();
        match self.controller.properties() {
            PropertiesPhase::Closed => {
                let load = Button::outline("media-properties-load", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Info)
                    .label(library_text(lang, LT::PropertiesRetry))
                    .accessibility_id("media.properties.load")
                    .disabled(busy)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                        this.on_properties_retry_click(retry_id.clone(), cx)
                    }));
                props_block = props_block.child(load.into_any_element());
            }
            PropertiesPhase::Loading(_) => {
                props_block = props_block.child(Self::library_loading_row(
                    palette,
                    cx,
                    library_text(lang, LT::PropertiesLoading),
                ));
            }
            PropertiesPhase::Failed { error, .. } => {
                let retry = Button::outline("media-properties-retry", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Refresh)
                    .label(library_text(lang, LT::PropertiesRetry))
                    .accessibility_id("media.properties.retry")
                    .disabled(busy)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                        this.on_properties_retry_click(retry_id.clone(), cx)
                    }));
                props_block = props_block
                    .child(Self::notice_row(
                        palette,
                        cx,
                        format!(
                            "{}: {}",
                            library_text(lang, LT::PropertiesFailed),
                            error_text(lang, error)
                        ),
                        IconKind::CircleAlert,
                        palette.accessible.error,
                    ))
                    .child(retry.into_any_element());
            }
            PropertiesPhase::Ready(info) => {
                let folder = if info.folder_id.is_none() {
                    library_text(lang, LT::DestinationRoot).to_owned()
                } else {
                    info.folder_path.join(" / ")
                };
                let tags = if info.tags.is_empty() {
                    library_text(lang, LT::TagsNone).to_owned()
                } else {
                    info.tags
                        .iter()
                        .map(|tag| tag.name.clone())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let rows = div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .rounded(px(DSH_RADIUS_LG))
                    .border(px(DSH_HAIRLINE_WIDTH))
                    .border_color(color(palette.border.l1))
                    .bg(color(palette.bg.layer_1))
                    .overflow_hidden()
                    .child(Self::info_row(
                        palette,
                        cx,
                        library_text(lang, LT::FieldFilename),
                        info.filename.clone(),
                        DSH_TYPE_CONTROL,
                    ))
                    .child(Self::info_row(
                        palette,
                        cx,
                        library_text(lang, LT::FieldMime),
                        format!("{} ({})", info.mime, info.media_type),
                        DSH_TYPE_CONTROL,
                    ))
                    .child(Self::info_row(
                        palette,
                        cx,
                        library_text(lang, LT::FieldSize),
                        format!("{} ({} bytes)", format_bytes(info.size), info.size),
                        DSH_TYPE_CONTROL,
                    ))
                    .child(Self::info_row(
                        palette,
                        cx,
                        library_text(lang, LT::FieldFolder),
                        folder,
                        DSH_TYPE_CONTROL,
                    ))
                    .child(Self::info_row(
                        palette,
                        cx,
                        library_text(lang, LT::FieldTags),
                        tags,
                        DSH_TYPE_CONTROL,
                    ))
                    .child(Self::info_row(
                        palette,
                        cx,
                        library_text(lang, LT::FieldCreated),
                        format_timestamp(info.created_at),
                        DSH_TYPE_SMALL,
                    ))
                    .child(Self::info_row(
                        palette,
                        cx,
                        library_text(lang, LT::FieldSha),
                        info.sha256.clone(),
                        DSH_TYPE_CODE_SMALL,
                    ))
                    .child(Self::info_row(
                        palette,
                        cx,
                        library_text(lang, LT::FieldId),
                        info.id.clone(),
                        DSH_TYPE_SMALL,
                    ));
                let refresh = Button::ghost("media-properties-refresh", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Refresh)
                    .label(library_text(lang, LT::PropertiesRetry))
                    .accessibility_id("media.properties.refresh")
                    .disabled(busy)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                        this.on_properties_retry_click(retry_id.clone(), cx)
                    }));
                props_block = props_block.child(rows).child(refresh.into_any_element());
            }
        }
        card = card.child(props_block);

        // ---- 资产标签
        let mut tags_block = div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_6))
            .child(
                apply_type(
                    div().text_color(color(palette.label.secondary)),
                    DSH_TYPE_MICRO_STRONG,
                )
                .child(library_text(lang, LT::AssetTagsTitle)),
            )
            .child(Self::library_small(
                palette,
                library_text(lang, LT::AssetTagsHint),
            ));
        if let PropertiesPhase::Ready(info) = self.controller.properties() {
            let active_names: Vec<String> = info.tags.iter().map(|tag| tag.name.clone()).collect();
            match self.controller.tags() {
                LibraryLoad::Ready(tags) if !tags.is_empty() => {
                    let mut toggles = div()
                        .flex_row_dir(cx)
                        .items_center()
                        .flex_wrap()
                        .w_full()
                        .min_w_0()
                        .gap(px(DSH_SPACE_6));
                    for (index, tag) in tags.iter().enumerate() {
                        let active = active_names.iter().any(|name| name == &tag.name);
                        let name = tag.name.clone();
                        toggles = toggles.child(
                            Pill::new(
                                format!("media-asset-tag-{index}"),
                                palette,
                                tag.name.clone(),
                            )
                            .icon(if active {
                                IconKind::Check
                            } else {
                                IconKind::Plus
                            })
                            .active(active)
                            .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                                this.on_asset_tag_toggle_click(name.clone(), active, cx)
                            }))
                            .into_any_element(),
                        );
                    }
                    tags_block = tags_block.child(toggles);
                    if !active_names.is_empty() {
                        let clear = Button::ghost("media-asset-tags-clear", palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Close)
                            .label(library_text(lang, LT::AssetTagsClear))
                            .accessibility_id("media.asset-tags.clear")
                            .disabled(busy)
                            .on_click(cx.listener(Self::on_asset_tags_clear_click));
                        tags_block = tags_block.child(clear.into_any_element());
                    }
                }
                LibraryLoad::Ready(_) => {
                    tags_block = tags_block.child(Self::library_small(
                        palette,
                        library_text(lang, LT::TagEmpty),
                    ));
                }
                LibraryLoad::Idle | LibraryLoad::Loading | LibraryLoad::Failed(_) => {}
            }
        }
        card = card.child(tags_block);

        // ---- 移动 / 复制
        let mut move_copy = div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_8))
            .child(
                apply_type(
                    div().text_color(color(palette.label.secondary)),
                    DSH_TYPE_MICRO_STRONG,
                )
                .child(library_text(lang, LT::MoveTitle)),
            );
        let mut move_destinations = div()
            .flex_row_dir(cx)
            .items_center()
            .flex_wrap()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_6))
            .child(
                Button::outline("media-move-root", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Folder)
                    .label(library_text(lang, LT::DestinationRoot))
                    .accessibility_id("media.move.root")
                    .disabled(busy)
                    .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                        this.on_move_media_click(None, cx)
                    }))
                    .into_any_element(),
            );
        let mut copy_destinations = div()
            .flex_row_dir(cx)
            .items_center()
            .flex_wrap()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_6))
            .child(
                Button::outline("media-copy-root", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Folder)
                    .label(library_text(lang, LT::DestinationRoot))
                    .accessibility_id("media.copy.root")
                    .disabled(busy)
                    .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                        this.on_copy_media_click(None, cx)
                    }))
                    .into_any_element(),
            );
        if let LibraryLoad::Ready(folders) = self.controller.folders() {
            for (index, folder) in folders.iter().enumerate() {
                let label = self.controller.folder_path_names(&folder.id).join(" / ");
                let move_target = folder.id.clone();
                let copy_target = folder.id.clone();
                move_destinations = move_destinations.child(
                    Button::outline(format!("media-move-{index}"), palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::Folder)
                        .label(label.clone())
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                            this.on_move_media_click(Some(move_target.clone()), cx)
                        }))
                        .into_any_element(),
                );
                copy_destinations = copy_destinations.child(
                    Button::outline(format!("media-copy-{index}"), palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::Folder)
                        .label(label)
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                            this.on_copy_media_click(Some(copy_target.clone()), cx)
                        }))
                        .into_any_element(),
                );
            }
        }
        let mut conflict_row = div()
            .flex_row_dir(cx)
            .items_center()
            .flex_wrap()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_6));
        for (conflict, key) in [
            (MediaCopyConflict::Rename, LT::ConflictRename),
            (MediaCopyConflict::Fail, LT::ConflictFail),
            (MediaCopyConflict::Overwrite, LT::ConflictOverwrite),
        ] {
            conflict_row = conflict_row.child(
                Pill::new(
                    format!("media-copy-conflict-{}", conflict.as_str()),
                    palette,
                    library_text(lang, key),
                )
                .icon(IconKind::Filter)
                .active(self.controller.copy_conflict() == conflict)
                .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                    this.on_copy_conflict_click(conflict, cx)
                }))
                .into_any_element(),
            );
        }
        move_copy = move_copy
            .child(move_destinations)
            .child(
                apply_type(
                    div().text_color(color(palette.label.secondary)),
                    DSH_TYPE_MICRO_STRONG,
                )
                .child(library_text(lang, LT::CopyTitle)),
            )
            .child(Self::library_small(
                palette,
                library_text(lang, LT::CopyConflictLabel),
            ))
            .child(conflict_row)
            .child(copy_destinations);
        card = card.child(move_copy);

        // ---- 下载真实内容
        let download_button = Button::outline("media-download", palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Download)
            .label(library_text(lang, LT::DownloadAction))
            .accessibility_id("media.download")
            .disabled(matches!(
                self.controller.download(),
                DownloadPhase::Loading(_)
            ))
            .on_click(cx.listener({
                let id = asset_id.clone();
                move |this, _: &ClickEvent, _window, cx| this.on_download_click(id.clone(), cx)
            }));
        let mut download_block = div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_6))
            .child(download_button.into_any_element());
        match self.controller.download() {
            DownloadPhase::Idle => {}
            DownloadPhase::Loading(_) => {
                download_block = download_block.child(Self::library_loading_row(
                    palette,
                    cx,
                    library_text(lang, LT::Downloading),
                ));
            }
            DownloadPhase::Failed { error, .. } => {
                let retry = Button::outline("media-download-retry", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Refresh)
                    .label(library_text(lang, LT::DownloadRetry))
                    .accessibility_id("media.download.retry")
                    .on_click(cx.listener({
                        let id = asset_id.clone();
                        move |this, _: &ClickEvent, _window, cx| {
                            this.on_download_click(id.clone(), cx)
                        }
                    }));
                download_block = download_block
                    .child(Self::notice_row(
                        palette,
                        cx,
                        format!(
                            "{}: {}",
                            library_text(lang, LT::DownloadFailed),
                            error_text(lang, error)
                        ),
                        IconKind::CircleAlert,
                        palette.accessible.error,
                    ))
                    .child(retry.into_any_element());
            }
            DownloadPhase::Ready(download) => {
                let done = library_text(lang, LT::DownloadDone)
                    .replace("{filename}", &download.asset.filename)
                    .replace("{size}", &download.content.data.len().to_string());
                let hint = if cfg!(target_arch = "wasm32") {
                    library_text(lang, LT::DownloadWebHint)
                } else {
                    library_text(lang, LT::DownloadNativeHint)
                };
                let text_ready = download.text().is_some();
                let copy_text = Button::outline("media-download-copy-text", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Copy)
                    .label(library_text(lang, LT::DownloadCopyText))
                    .accessibility_id("media.download.copy-text")
                    .disabled(!text_ready)
                    .on_click(cx.listener(Self::on_copy_download_text_click));
                let copy_base64 = Button::outline("media-download-copy-base64", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Copy)
                    .label(library_text(lang, LT::DownloadCopyBase64))
                    .accessibility_id("media.download.copy-base64")
                    .on_click(cx.listener(Self::on_copy_download_base64_click));
                // Only the wasm build appends the browser-download button, so `mut` is
                // required there but unused on native targets.
                #[allow(unused_mut)]
                let mut actions = div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(DSH_SPACE_8))
                    .child(copy_text.into_any_element())
                    .child(copy_base64.into_any_element());
                #[cfg(target_arch = "wasm32")]
                {
                    let save = Button::primary("media-download-browser", palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::Download)
                        .label(library_text(lang, LT::DownloadSaveBrowser))
                        .accessibility_id("media.download.browser")
                        .on_click(cx.listener(Self::on_download_browser_click));
                    actions = actions.child(save.into_any_element());
                }
                download_block = download_block
                    .child(Self::notice_row(
                        palette,
                        cx,
                        done,
                        IconKind::CircleCheck,
                        palette.accessible.success,
                    ))
                    .child(Self::library_small(palette, hint))
                    .child(actions);
                if !text_ready {
                    download_block = download_block.child(Self::library_small(
                        palette,
                        library_text(lang, LT::DownloadTextUnavailable),
                    ));
                }
                download_block = download_block.child(Self::library_small(
                    palette,
                    library_text(lang, LT::DownloadCopyHint),
                ));
            }
        }
        card = card.child(download_block);

        // ---- 缩略图
        let thumbnail_button = Button::outline("media-thumbnail", palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Image)
            .label(library_text(lang, LT::ThumbnailAction))
            .accessibility_id("media.thumbnail")
            .disabled(matches!(
                self.controller.thumbnail(),
                ThumbnailPhase::Loading(_)
            ))
            .on_click(cx.listener({
                let id = asset_id.clone();
                move |this, _: &ClickEvent, _window, cx| this.on_thumbnail_click(id.clone(), cx)
            }));
        let mut thumbnail_block = div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_6))
            .child(thumbnail_button.into_any_element());
        match self.controller.thumbnail() {
            ThumbnailPhase::Idle => {}
            ThumbnailPhase::Loading(_) => {
                thumbnail_block = thumbnail_block.child(Self::library_loading_row(
                    palette,
                    cx,
                    library_text(lang, LT::ThumbnailLoading),
                ));
            }
            ThumbnailPhase::Unsupported(_) => {
                thumbnail_block = thumbnail_block.child(Self::notice_row(
                    palette,
                    cx,
                    library_text(lang, LT::ThumbnailUnsupported),
                    IconKind::Info,
                    palette.accessible.warning,
                ));
            }
            ThumbnailPhase::Failed { error, .. } => {
                thumbnail_block = thumbnail_block.child(Self::notice_row(
                    palette,
                    cx,
                    format!(
                        "{}: {}",
                        library_text(lang, LT::ThumbnailFailed),
                        error_text(lang, error)
                    ),
                    IconKind::CircleAlert,
                    palette.accessible.error,
                ));
            }
            ThumbnailPhase::Ready { bytes, .. } => {
                thumbnail_block = thumbnail_block.child(Self::notice_row(
                    palette,
                    cx,
                    library_text(lang, LT::ThumbnailReady)
                        .replace("{size}", &bytes.len().to_string()),
                    IconKind::CircleCheck,
                    palette.accessible.success,
                ));
                if let Some(format) = media_image_format(&asset.media_type) {
                    let image = Arc::new(Image::from_bytes(format, bytes.clone()));
                    thumbnail_block = thumbnail_block.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .rounded(px(DSH_RADIUS_LG))
                            .border(px(DSH_HAIRLINE_WIDTH))
                            .border_color(color(palette.border.l1))
                            .overflow_hidden()
                            .child(
                                img(image)
                                    .w_full()
                                    .h(px(160.0))
                                    .object_fit(ObjectFit::Contain),
                            ),
                    );
                }
            }
        }
        card = card.child(thumbnail_block);
        Some(card.into_any_element())
    }

    fn shares_section(&self, palette: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.controller.action_running();
        let selected = self.controller.selected().is_some();
        let mut section = div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_8))
            .p(px(DSH_SPACE_16))
            .rounded(px(DSH_RADIUS_XL))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_1))
            .child(Self::library_heading(
                palette,
                cx,
                IconKind::Globe,
                library_text(lang, LT::SharesTitle),
            ));
        let mut ttl_row = div()
            .flex_row_dir(cx)
            .items_center()
            .flex_wrap()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_6))
            .child(
                apply_type(
                    div().text_color(color(palette.label.secondary)),
                    DSH_TYPE_MICRO,
                )
                .child(library_text(lang, LT::ShareTtlLabel)),
            );
        for (seconds, key) in [
            (3600u64, LT::Ttl1Hour),
            (86400, LT::Ttl1Day),
            (604800, LT::Ttl7Days),
            (2592000, LT::Ttl30Days),
        ] {
            ttl_row = ttl_row.child(
                Pill::new(
                    format!("media-share-ttl-{seconds}"),
                    palette,
                    library_text(lang, key),
                )
                .icon(IconKind::Clock)
                .active(self.controller.share_ttl_seconds() == seconds)
                .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                    this.on_share_ttl_click(seconds, cx)
                }))
                .into_any_element(),
            );
        }
        let create = Button::primary("media-share-create", palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Link)
            .label(library_text(lang, LT::ShareCreateAction))
            .accessibility_id("media.share.create")
            .disabled(!selected || busy)
            .on_click(cx.listener(Self::on_share_create_click));
        section = section.child(ttl_row).child(create.into_any_element());
        if !selected {
            section = section.child(Self::library_small(
                palette,
                library_text(lang, LT::ShareSelectFirst),
            ));
        }

        if let Some(created) = self.controller.share_created() {
            let dismiss = Button::ghost("media-share-dismiss", palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Check)
                .label(library_text(lang, LT::ShareDismiss))
                .accessibility_id("media.share.dismiss")
                .on_click(cx.listener(Self::on_share_dismiss_click));
            let copy_token = Button::outline("media-share-copy-token", palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Copy)
                .label(library_text(lang, LT::ShareCopyToken))
                .accessibility_id("media.share.copy-token")
                .on_click(cx.listener(Self::on_share_copy_token_click));
            let copy_url = Button::outline("media-share-copy-url", palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Copy)
                .label(library_text(lang, LT::ShareCopyUrl))
                .accessibility_id("media.share.copy-url")
                .on_click(cx.listener(Self::on_share_copy_url_click));
            let token_row = Self::info_row(
                palette,
                cx,
                library_text(lang, LT::ShareTokenLabel),
                created.token.clone(),
                DSH_TYPE_CODE_SMALL,
            );
            let url_row = Self::info_row(
                palette,
                cx,
                library_text(lang, LT::ShareUrlLabel),
                created.url.clone(),
                DSH_TYPE_CODE_SMALL,
            );
            let panel = div()
                .v_flex()
                .w_full()
                .min_w_0()
                .gap(px(DSH_SPACE_8))
                .p(px(DSH_SPACE_12))
                .rounded(px(DSH_RADIUS_LG))
                .border(px(DSH_HAIRLINE_WIDTH))
                .border_color(color(palette.border.l2))
                .bg(color(palette.bg.layer_2))
                .child(Self::notice_row(
                    palette,
                    cx,
                    library_text(lang, LT::ShareCreatedOnce),
                    IconKind::Link,
                    palette.accessible.info,
                ))
                .child(token_row)
                .child(url_row)
                .child(
                    div()
                        .flex_row_dir(cx)
                        .items_center()
                        .flex_wrap()
                        .gap(px(DSH_SPACE_8))
                        .child(copy_token.into_any_element())
                        .child(copy_url.into_any_element())
                        .child(dismiss.into_any_element()),
                )
                .child(Self::library_small(
                    palette,
                    library_text(lang, LT::SharePublicHint),
                ));
            section = section.child(panel);
        }

        match self.controller.shares() {
            LibraryLoad::Idle | LibraryLoad::Loading => {
                section = section.child(Self::library_loading_row(
                    palette,
                    cx,
                    library_text(lang, LT::ShareLoading),
                ));
            }
            LibraryLoad::Failed(error) => {
                let retry = Button::outline("media-shares-retry", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Refresh)
                    .label(library_text(lang, LT::Retry))
                    .accessibility_id("media.shares.retry")
                    .on_click(
                        cx.listener(|this, _: &ClickEvent, _window, cx| this.start_shares(cx)),
                    );
                section = section
                    .child(Self::notice_row(
                        palette,
                        cx,
                        format!(
                            "{}: {}",
                            library_text(lang, LT::ShareLoadFailed),
                            error_text(lang, error)
                        ),
                        IconKind::CircleAlert,
                        palette.accessible.error,
                    ))
                    .child(retry.into_any_element());
            }
            LibraryLoad::Ready(shares) => {
                if shares.is_empty() {
                    section = section.child(Self::library_small(
                        palette,
                        library_text(lang, LT::ShareListEmpty),
                    ));
                } else {
                    let now = now_unix_ms();
                    let mut rows = div().v_flex().w_full().min_w_0().gap(px(DSH_SPACE_6));
                    for (index, share) in shares.iter().enumerate() {
                        let status = if share.revoked_at.is_some() {
                            library_text(lang, LT::ShareStatusRevoked)
                        } else if share.expires_at <= now {
                            library_text(lang, LT::ShareStatusExpired)
                        } else {
                            library_text(lang, LT::ShareStatusActive)
                        };
                        let mut row = div()
                            .flex_row_dir(cx)
                            .items_center()
                            .flex_wrap()
                            .w_full()
                            .min_w_0()
                            .gap(px(DSH_SPACE_8))
                            .child(
                                Icon::new(IconKind::Globe)
                                    .size(14.0)
                                    .color(color(palette.label.secondary)),
                            )
                            .child(
                                apply_type(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .whitespace_normal()
                                        .text_color(color(palette.label.primary)),
                                    DSH_TYPE_SMALL,
                                )
                                .child(format!(
                                    "{} · {} · {}",
                                    library_text(lang, LT::ShareMediaFormat)
                                        .replace("{media_id}", &share.media_id),
                                    library_text(lang, LT::ShareExpiresFormat)
                                        .replace("{time}", &format_timestamp(share.expires_at)),
                                    status
                                )),
                            );
                        if share.revoked_at.is_none() {
                            let id = share.id.clone();
                            let revoke =
                                Button::ghost(format!("media-share-revoke-{index}"), palette)
                                    .size(ButtonSize::Sm)
                                    .icon(IconKind::Close)
                                    .label(library_text(lang, LT::ShareRevoke))
                                    .accessibility_id(format!("media.share.revoke.{index}"))
                                    .disabled(busy)
                                    .on_click(cx.listener(
                                        move |this, _: &ClickEvent, _window, cx| {
                                            this.on_share_revoke_click(id.clone(), cx)
                                        },
                                    ));
                            row = row.child(revoke.into_any_element());
                        }
                        rows = rows.child(row);
                    }
                    section = section.child(rows);
                }
            }
        }
        section.into_any_element()
    }

    /// 列表卡片里的真实筛选条：文件名搜索、当前筛选摘要、全部清除。
    pub(super) fn filter_bar(
        &self,
        palette: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let input_slot: AnyElement = match &self.search_input {
            Some(input) => div()
                .w_full()
                .min_w_0()
                .child(
                    InputField::new(input, palette)
                        .aria_label(library_text(lang, LT::SearchPlaceholder))
                        .accessibility_id("media.filter.search"),
                )
                .into_any_element(),
            None => div().w_full().into_any_element(),
        };
        let search = Button::outline("media-search-apply", palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Search)
            .label(library_text(lang, LT::SearchAction))
            .accessibility_id("media.search.apply")
            .on_click(cx.listener(Self::on_search_submit_click));
        let clear_search = Button::ghost("media-search-clear", palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Close)
            .label(library_text(lang, LT::SearchClear))
            .accessibility_id("media.search.clear")
            .on_click(cx.listener(Self::on_search_clear_click));
        let clear_all = Button::ghost("media-filters-clear", palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Filter)
            .label(library_text(lang, LT::ClearFilters))
            .accessibility_id("media.filters.clear")
            .on_click(cx.listener(Self::on_clear_filters_click));
        let mut parts: Vec<String> = Vec::new();
        if let Some(folder) = self.controller.folder_filter() {
            let label = if folder == "root" || folder == "unfiled" {
                library_text(lang, LT::RootFolder).to_owned()
            } else {
                self.controller.folder_path_names(folder).join(" / ")
            };
            parts.push(format!("{}: {label}", library_text(lang, LT::FoldersTitle)));
        }
        if let Some(tag) = self.controller.tag_filter() {
            parts.push(library_text(lang, LT::TagFilterActive).replace("{tag}", tag));
        }
        if let Some(media_type) = self.controller.filter() {
            parts.push(format!(
                "{}: {media_type}",
                text(lang, MediaTextKey::FieldType)
            ));
        }
        if let Some(query) = self.controller.search_query() {
            parts.push(format!("{}: {query}", library_text(lang, LT::SearchAction)));
        }
        let summary = if parts.is_empty() {
            library_text(lang, LT::FilterNone).to_owned()
        } else {
            parts.join(" · ")
        };
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_6))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_8))
                    .child(div().flex_1().min_w_0().child(input_slot))
                    .child(search.into_any_element())
                    .child(clear_search.into_any_element())
                    .child(clear_all.into_any_element()),
            )
            .child(Self::library_small(palette, summary))
            .into_any_element()
    }
}
