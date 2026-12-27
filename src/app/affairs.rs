//! 办事卡片：ehall 页签与 68 张卡片的归一化、缓存与 launch 票据。
//!
//! 只读；登录/会话复用 `adapters::ehall`。响应字段是前端契约，不把
//! 平台原始 JSON 直接透出。

use crate::{
    adapters::{
        bpm_form::{
            ATTACHMENT_EXTENSIONS, BpmForm, BpmFormSchema, BpmSchemaField, BpmSchemaOption,
            MAX_ATTACHMENT_SIZE, accepted_attachment_extensions,
        },
        ehall::{EhallClient, EhallConfig},
    },
    bootstrap::config::Config,
};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Mutex,
};

const CACHE_TTL_SECS: i64 = 600;
const FORM_TTL_SECS: i64 = 1800;

#[derive(Clone, Debug, Serialize)]
pub struct AffairsCategory {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct AffairsTab {
    pub id: String,
    pub name: String,
    pub categories: Vec<AffairsCategory>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AffairsCard {
    pub id: String,
    pub name: String,
    pub department: String,
    pub tab: String,
    pub category: String,
    pub category_id: String,
    pub kind: &'static str,
    pub url: Option<String>,
    pub heat: i64,
    pub collected: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct AffairsList {
    pub total: usize,
    pub items: Vec<AffairsCard>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AffairsLaunch {
    pub url: String,
    pub target: String,
    pub expires_at: i64,
}

struct Cache {
    at: i64,
    tabs: Vec<AffairsTab>,
    cards: Vec<AffairsCard>,
}

enum PendingForm {
    Bpm { form: Box<BpmForm>, at: i64 },
    Xglckz { at: i64 },
    Unsupported { at: i64 },
}

#[derive(Clone, Debug)]
struct PendingAttachment {
    card_id: String,
    field_key: String,
    doc_unid: String,
    bpm_orunid: String,
    created_at: i64,
}

#[derive(Debug, Serialize)]
pub struct AffairsUploadResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl AffairsUploadResult {
    fn ok(attachment_id: String, name: String, size: usize) -> Self {
        Self {
            ok: true,
            attachment_id: Some(attachment_id),
            name: Some(name),
            size: Some(size),
            message: None,
        }
    }

    fn fail(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            attachment_id: None,
            name: None,
            size: None,
            message: Some(message.into()),
        }
    }
}

#[derive(Debug)]
pub enum FormError {
    NotFound,
    NotForm,
    Upstream(anyhow::Error),
}

#[derive(Debug, Serialize)]
pub struct AffairsSubmitResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub errors: Option<BTreeMap<String, String>>,
}

impl AffairsSubmitResult {
    fn ok(message: impl Into<String>, instance_id: Option<String>) -> Self {
        Self {
            ok: true,
            instance_id,
            message: Some(message.into()),
            errors: None,
        }
    }

    fn fail(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            instance_id: None,
            message: Some(message.into()),
            errors: None,
        }
    }
}

pub struct AffairsService {
    client: EhallClient,
    cache: Mutex<Option<Cache>>,
    pending: Mutex<HashMap<String, PendingForm>>,
    attachments: Mutex<HashMap<String, PendingAttachment>>,
}

impl AffairsService {
    pub fn from_config(config: &Config) -> Result<Self> {
        Ok(Self {
            client: EhallClient::new(EhallConfig::from_config(config)?),
            cache: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            attachments: Mutex::new(HashMap::new()),
        })
    }

    pub async fn tabs(&self) -> Result<Vec<AffairsTab>> {
        Ok(self.load().await?.tabs)
    }

    pub async fn list(
        &self,
        tab: Option<&str>,
        q: Option<&str>,
        page: usize,
        size: usize,
    ) -> Result<AffairsList> {
        let cache = self.load().await?;
        let tab = tab.unwrap_or("all").trim();
        let q = q.unwrap_or("").trim().to_lowercase();
        let mut items: Vec<AffairsCard> = cache
            .cards
            .into_iter()
            .filter(|card| tab == "all" || card.tab == tab)
            .filter(|card| {
                q.is_empty()
                    || card.name.to_lowercase().contains(&q)
                    || card.department.to_lowercase().contains(&q)
                    || card.category.to_lowercase().contains(&q)
            })
            .collect();
        let total = items.len();
        let page = page.max(1);
        let size = size.clamp(1, 500);
        let start = (page - 1).saturating_mul(size);
        items = items.into_iter().skip(start).take(size).collect();
        Ok(AffairsList { total, items })
    }

    pub async fn launch(&self, id: &str) -> Result<Option<AffairsLaunch>> {
        let cache = self.load().await?;
        let Some(card) = cache.cards.into_iter().find(|card| card.id == id) else {
            return Ok(None);
        };
        let target = card
            .url
            .clone()
            .unwrap_or_else(|| self.client.base().to_owned());
        if let Some((url, expires_at)) = self.client.launch_ticket(&target, card.kind).await? {
            return Ok(Some(AffairsLaunch {
                url,
                target,
                expires_at,
            }));
        }
        Ok(Some(AffairsLaunch {
            url: target.clone(),
            target,
            expires_at: crate::util::now() + 300,
        }))
    }

    /// 按需取表单 schema；同时缓存打开表单时的 `WF_DocUnid` 供提交使用。
    pub async fn form(&self, id: &str) -> std::result::Result<BpmFormSchema, FormError> {
        let cache = self.load().await.map_err(FormError::Upstream)?;
        let Some(card) = cache.cards.into_iter().find(|card| card.id == id) else {
            return Err(FormError::NotFound);
        };
        if card.kind != "form" {
            return Err(FormError::NotForm);
        }
        let url = card.url.clone().unwrap_or_default();
        let now = crate::util::now();
        self.prune_expired(now).await;
        if url.contains("/xglckz/") || url.contains("processRun?processId=") {
            let schema = xglckz_schema(&self.client, &url)
                .await
                .map_err(FormError::Upstream)?;
            self.cleanup_card_attachments(id).await;
            self.pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(id.to_owned(), PendingForm::Xglckz { at: now });
            return Ok(schema);
        }
        if url.contains("/bpm/r") || url.contains("wf_num=") {
            let html = match self.client.bpm_form_html(&url).await {
                Ok(html) => html,
                Err(error) => {
                    let message = format!("{error:#}");
                    if message.contains("缺少 linkeyform") {
                        let schema = unsupported_schema(
                            &card.name,
                            "该事项在 ehall 平台侧表单打开异常，请在网页版办理",
                        );
                        self.cleanup_card_attachments(id).await;
                        self.pending
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .insert(id.to_owned(), PendingForm::Unsupported { at: now });
                        return Ok(schema);
                    }
                    return Err(FormError::Upstream(error));
                }
            };
            let form = BpmForm::parse(&html).map_err(FormError::Upstream)?;
            let schema = form.schema.clone();
            self.cleanup_card_attachments(id).await;
            self.pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(
                    id.to_owned(),
                    PendingForm::Bpm {
                        form: Box::new(form),
                        at: now,
                    },
                );
            return Ok(schema);
        }
        Err(FormError::Upstream(anyhow::anyhow!(
            "不支持的办事项地址：{url}"
        )))
    }

    pub async fn submit(
        &self,
        id: &str,
        values: &serde_json::Map<String, Value>,
    ) -> AffairsSubmitResult {
        let now = crate::util::now();
        self.prune_expired(now).await;
        let pending = {
            let guard = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.get(id).map(|item| match item {
                PendingForm::Bpm { form, at } => PendingForm::Bpm {
                    form: Box::new(form.as_ref().clone()),
                    at: *at,
                },
                PendingForm::Xglckz { at } => PendingForm::Xglckz { at: *at },
                PendingForm::Unsupported { at } => PendingForm::Unsupported { at: *at },
            })
        };
        let Some(pending) = pending else {
            return AffairsSubmitResult::fail("表单已过期，请重新打开再提交");
        };
        match pending {
            PendingForm::Xglckz { .. } => {
                AffairsSubmitResult::fail("学工流程表单暂不支持原生提交，请在网页版办理")
            }
            PendingForm::Unsupported { .. } => {
                AffairsSubmitResult::fail("该表单暂不支持原生提交，请在网页版办理")
            }
            PendingForm::Bpm { form, at } => {
                if now - at >= FORM_TTL_SECS {
                    return AffairsSubmitResult::fail("表单已过期，请重新打开再提交");
                }
                if form.schema.has_unsupported() {
                    return AffairsSubmitResult::fail("该表单含暂不支持的控件，请在网页版办理");
                }
                let mut field_errors: BTreeMap<String, String> = BTreeMap::new();
                for field in form
                    .schema
                    .fields
                    .iter()
                    .filter(|field| field.kind == "upload")
                {
                    let ids = attachment_ids_from_values(values.get(&field.key));
                    if ids.is_empty() {
                        if field.required {
                            field_errors.insert(field.key.clone(), "请上传附件".to_owned());
                        }
                        continue;
                    }
                    let guard = self
                        .attachments
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    for attachment_id in &ids {
                        let valid = guard.get(attachment_id).is_some_and(|attachment| {
                            attachment.card_id == id
                                && attachment.field_key == field.key
                                && attachment.doc_unid == form.doc_unid
                                && now - attachment.created_at < FORM_TTL_SECS
                        });
                        if !valid {
                            field_errors
                                .insert(field.key.clone(), "附件已过期，请重新上传".to_owned());
                            break;
                        }
                    }
                }
                if !field_errors.is_empty() {
                    return AffairsSubmitResult {
                        ok: false,
                        instance_id: None,
                        message: Some("请检查表单填写".to_owned()),
                        errors: Some(field_errors),
                    };
                }
                let pairs = form.submit_pairs(values);
                let doc_unid = pairs
                    .iter()
                    .find(|(key, _)| key == "WF_DocUnid")
                    .map(|(_, value)| value.clone());
                match self.client.bpm_submit(&pairs).await {
                    Ok(body) => {
                        let result = parse_bpm_submit_response(&body, doc_unid);
                        if result.ok {
                            self.pending
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .remove(id);
                            self.attachments
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .retain(|_, attachment| attachment.card_id != id);
                        }
                        result
                    }
                    Err(error) => {
                        eprintln!("[affairs] BPM submit failed: {error:#}");
                        AffairsSubmitResult::fail(format!(
                            "提交失败：{}",
                            crate::adapters::cas_login::truncate(&error.to_string(), 160)
                        ))
                    }
                }
            }
        }
    }

    async fn prune_expired(&self, now: i64) {
        let expired = {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            pending.retain(|_, item| match item {
                PendingForm::Bpm { at, .. }
                | PendingForm::Xglckz { at }
                | PendingForm::Unsupported { at } => now - *at < FORM_TTL_SECS,
            });
            let active_docs: HashSet<(String, String)> = pending
                .iter()
                .filter_map(|(card_id, item)| match item {
                    PendingForm::Bpm { form, .. } => Some((card_id.clone(), form.doc_unid.clone())),
                    _ => None,
                })
                .collect();
            let mut attachments = self
                .attachments
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let expired_keys: Vec<String> = attachments
                .iter()
                .filter(|(_, attachment)| {
                    now - attachment.created_at >= FORM_TTL_SECS
                        || !active_docs
                            .contains(&(attachment.card_id.clone(), attachment.doc_unid.clone()))
                })
                .map(|(key, _)| key.clone())
                .collect();
            expired_keys
                .into_iter()
                .filter_map(|key| attachments.remove(&key))
                .collect::<Vec<_>>()
        };
        for attachment in expired {
            if let Err(error) = self
                .client
                .bpm_delete_attachment(&attachment.bpm_orunid)
                .await
            {
                eprintln!(
                    "[affairs] cleanup attachment {} failed: {error:#}",
                    attachment.bpm_orunid
                );
            }
        }
    }

    async fn cleanup_card_attachments(&self, card_id: &str) {
        let removed: Vec<PendingAttachment> = {
            let mut guard = self
                .attachments
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let keys: Vec<String> = guard
                .iter()
                .filter(|(_, attachment)| attachment.card_id == card_id)
                .map(|(key, _)| key.clone())
                .collect();
            keys.into_iter()
                .filter_map(|key| guard.remove(&key))
                .collect()
        };
        for attachment in removed {
            if let Err(error) = self
                .client
                .bpm_delete_attachment(&attachment.bpm_orunid)
                .await
            {
                eprintln!(
                    "[affairs] cleanup attachment {} failed: {error:#}",
                    attachment.bpm_orunid
                );
            }
        }
    }

    pub async fn upload_attachment(
        &self,
        card_id: &str,
        field_key: &str,
        filename: &str,
        content_type: Option<&str>,
        data: Vec<u8>,
    ) -> AffairsUploadResult {
        if data.len() as u64 > MAX_ATTACHMENT_SIZE {
            return AffairsUploadResult::fail("文件超过 10MB");
        }
        if data.is_empty() {
            return AffairsUploadResult::fail("文件内容为空");
        }
        let filename = sanitize_filename(filename);
        if filename.is_empty() {
            return AffairsUploadResult::fail("缺少文件名");
        }
        if !attachment_extension_allowed(&filename) {
            return AffairsUploadResult::fail("不支持的文件类型");
        }
        let now = crate::util::now();
        self.prune_expired(now).await;
        let form = {
            let guard = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match guard.get(card_id) {
                Some(PendingForm::Bpm { form, at }) if now - *at < FORM_TTL_SECS => form.clone(),
                Some(PendingForm::Bpm { .. }) => {
                    return AffairsUploadResult::fail("表单已过期，请重新打开再上传");
                }
                Some(PendingForm::Xglckz { .. }) | Some(PendingForm::Unsupported { .. }) => {
                    return AffairsUploadResult::fail("该表单附件暂不支持上传");
                }
                None => return AffairsUploadResult::fail("表单已过期，请重新打开再上传"),
            }
        };
        let field = form
            .schema
            .fields
            .iter()
            .find(|field| field.key == field_key && field.kind == "upload");
        if field.is_none() {
            return AffairsUploadResult::fail("未知的附件字段");
        }
        let Some(fd_name) = field_key.strip_prefix("__file_") else {
            return AffairsUploadResult::fail("未知的附件字段");
        };
        let before = match self
            .client
            .bpm_list_attachments(&form.doc_unid, &form.process_id, fd_name)
            .await
        {
            Ok(list) => list,
            Err(error) => {
                eprintln!("[affairs] list attachments before upload failed: {error:#}");
                return AffairsUploadResult::fail(format!(
                    "上传失败：{}",
                    crate::adapters::cas_login::truncate(&error.to_string(), 120)
                ));
            }
        };
        let before_ids: HashSet<String> = before.into_iter().map(|item| item.orunid).collect();
        if let Err(error) = self
            .client
            .bpm_upload_attachment(
                &form.doc_unid,
                &form.process_id,
                &form.current_node_name,
                fd_name,
                &filename,
                content_type,
                &data,
            )
            .await
        {
            eprintln!("[affairs] upload attachment failed: {error:#}");
            return AffairsUploadResult::fail(format!(
                "上传失败：{}",
                crate::adapters::cas_login::truncate(&error.to_string(), 120)
            ));
        }
        let after = match self
            .client
            .bpm_list_attachments(&form.doc_unid, &form.process_id, fd_name)
            .await
        {
            Ok(list) => list,
            Err(error) => {
                eprintln!("[affairs] list attachments after upload failed: {error:#}");
                return AffairsUploadResult::fail("上传失败：未确认附件记录");
            }
        };
        let new_item = after
            .iter()
            .find(|item| {
                !before_ids.contains(&item.orunid) && item.display.contains(filename.as_str())
            })
            .or_else(|| after.iter().find(|item| !before_ids.contains(&item.orunid)));
        let Some(new_item) = new_item else {
            return AffairsUploadResult::fail("上传失败：未找到附件记录");
        };
        let attachment_id = format!("att_{}", &random_uuid().replace('-', "")[..24]);
        let attachment = PendingAttachment {
            card_id: card_id.to_owned(),
            field_key: field_key.to_owned(),
            doc_unid: form.doc_unid.clone(),
            bpm_orunid: new_item.orunid.clone(),
            created_at: now,
        };
        self.attachments
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(attachment_id.clone(), attachment);
        AffairsUploadResult::ok(attachment_id, filename, data.len())
    }

    async fn load(&self) -> Result<CacheView> {
        {
            let cache = self
                .cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(cache) = cache.as_ref()
                && crate::util::now() - cache.at < CACHE_TTL_SECS
            {
                return Ok(CacheView {
                    tabs: cache.tabs.clone(),
                    cards: cache.cards.clone(),
                });
            }
        }
        match self.refresh().await {
            Ok(view) => Ok(view),
            Err(error) => {
                // 拉取失败时优先用旧缓存；没有缓存才把错误交给 HTTP 层。
                let cache = self
                    .cache
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(cache) = cache.as_ref() {
                    eprintln!("[affairs] refresh failed, using stale cache: {error:#}");
                    return Ok(CacheView {
                        tabs: cache.tabs.clone(),
                        cards: cache.cards.clone(),
                    });
                }
                Err(error)
            }
        }
    }

    async fn refresh(&self) -> Result<CacheView> {
        let my_page = self.client.my_page().await?;
        let affairs = self.client.affairs().await?;
        let tabs = parse_tabs(&my_page);
        let cards = parse_cards(&affairs, &tabs);
        let view = CacheView {
            tabs: tabs.clone(),
            cards: cards.clone(),
        };
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *cache = Some(Cache {
            at: crate::util::now(),
            tabs,
            cards,
        });
        Ok(view)
    }
}

struct CacheView {
    tabs: Vec<AffairsTab>,
    cards: Vec<AffairsCard>,
}

fn array_of(value: &Value) -> Vec<&Value> {
    if let Some(items) = value.as_array() {
        return items.iter().collect();
    }
    for pointer in ["/data", "/data/rows", "/data/list", "/rows", "/list"] {
        if let Some(items) = value.pointer(pointer).and_then(Value::as_array) {
            return items.iter().collect();
        }
    }
    Vec::new()
}

fn text(item: &Value, key: &str) -> String {
    item.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

fn parse_tabs(value: &Value) -> Vec<AffairsTab> {
    array_of(value)
        .into_iter()
        .filter_map(|item| {
            let id = text(item, "id");
            if id.is_empty() {
                return None;
            }
            // 实际接口的 sort 是「JSON 字符串」：[{id,name},…]。
            let sort = match item.get("sort") {
                Some(Value::String(raw)) => serde_json::from_str::<Value>(raw).ok(),
                other => other.cloned(),
            };
            let categories: Vec<AffairsCategory> = sort
                .as_ref()
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|category| {
                            let id = text(category, "id");
                            let name = text(category, "name");
                            (!id.is_empty() && !name.is_empty())
                                .then_some(AffairsCategory { id, name })
                        })
                        .collect()
                })
                .unwrap_or_default();
            (!categories.is_empty()).then(|| AffairsTab {
                id,
                name: text(item, "name"),
                categories,
            })
        })
        .collect()
}

fn parse_cards(value: &Value, tabs: &[AffairsTab]) -> Vec<AffairsCard> {
    let mut category_tab = std::collections::BTreeMap::new();
    for tab in tabs {
        for category in &tab.categories {
            category_tab.insert(category.id.clone(), tab.id.clone());
            category_tab.insert(category.name.clone(), tab.id.clone());
        }
    }
    array_of(value)
        .into_iter()
        .filter_map(|item| {
            let id = text(item, "id");
            let name = text(item, "name");
            if id.is_empty() || name.is_empty() {
                return None;
            }
            let first_type = item.get("types").and_then(Value::as_array)?.first()?;
            let category_id = text(first_type, "id");
            let category = text(first_type, "name");
            let tab = category_tab
                .get(&category_id)
                .or_else(|| category_tab.get(&category))
                .cloned()
                .unwrap_or_else(|| "other".to_owned());
            let process_id = text(item, "processId");
            let url = {
                let url = text(item, "url");
                if url.is_empty() {
                    let phone = text(item, "phoneUrl");
                    (!phone.is_empty()).then_some(phone)
                } else {
                    Some(url)
                }
            };
            Some(AffairsCard {
                id,
                name,
                department: text(item, "departmentName"),
                tab,
                category,
                category_id,
                kind: if process_id.is_empty() {
                    "link"
                } else {
                    "form"
                },
                url,
                heat: item
                    .get("heatTotal")
                    .and_then(Value::as_i64)
                    .unwrap_or_default(),
                collected: item
                    .get("isCollect")
                    .and_then(Value::as_i64)
                    .is_some_and(|value| value != 0),
            })
        })
        .collect()
}

fn attachment_ids_from_values(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) if !text.trim().is_empty() => Some(text.clone()),
                _ => None,
            })
            .collect(),
        Some(Value::String(text)) if !text.trim().is_empty() => vec![text.clone()],
        _ => Vec::new(),
    }
}

fn sanitize_filename(filename: &str) -> String {
    let name = filename
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(filename)
        .trim();
    name.chars()
        .filter(|ch| !ch.is_control())
        .take(160)
        .collect::<String>()
}

fn attachment_extension_allowed(filename: &str) -> bool {
    let Some((_, ext)) = filename.rsplit_once('.') else {
        return false;
    };
    let ext = ext.trim().to_ascii_lowercase();
    ATTACHMENT_EXTENSIONS.contains(&ext.as_str())
}

fn parse_bpm_submit_response(body: &str, doc_unid: Option<String>) -> AffairsSubmitResult {
    let trimmed = body.trim();
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        let message = value
            .get("msg")
            .or_else(|| value.get("message"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or("申请已提交");
        let ok = value
            .get("Status")
            .or_else(|| value.get("status"))
            .and_then(Value::as_str)
            .is_some_and(|status| status.eq_ignore_ascii_case("ok"))
            || value.get("success").and_then(Value::as_bool) == Some(true)
            || value.get("code").and_then(Value::as_i64) == Some(200);
        if ok {
            return AffairsSubmitResult::ok(message, doc_unid);
        }
        return AffairsSubmitResult::fail(message);
    }
    AffairsSubmitResult::fail(format!(
        "提交失败：{}",
        crate::adapters::cas_login::truncate(trimmed, 160)
    ))
}

fn form_query(pairs: &[(&str, &str)]) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in pairs {
        serializer.append_pair(key, value);
    }
    serializer.finish()
}

fn random_uuid() -> String {
    use rand::Rng;
    let mut rng = rand::rng();
    let a = rng.random::<u32>();
    let b = rng.random::<u16>();
    let c = (rng.random::<u16>() & 0x0fff) | 0x4000;
    let d = (rng.random::<u16>() & 0x3fff) | 0x8000;
    let e = rng.random::<u64>() & 0xffff_ffff_ffff;
    format!("{a:08x}-{b:04x}-{c:04x}-{d:04x}-{e:012x}")
}

fn json_str(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

fn json_bool(value: &Value, key: &str) -> bool {
    value.get(key).and_then(Value::as_bool) == Some(true)
        || value.get(key).and_then(Value::as_str) == Some("true")
}

fn json_tooltip(value: &Value) -> Option<String> {
    let parts: Vec<&str> = ["zdsm", "zdts"]
        .into_iter()
        .filter_map(|key| value.get(key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join("；"))
}

async fn xglckz_options(
    client: &EhallClient,
    cache: &mut HashMap<String, Vec<BpmSchemaOption>>,
    data_tag: &str,
    fallback: Option<&Value>,
) -> Result<Vec<BpmSchemaOption>> {
    if let Some(options) = parse_inline_options(fallback)
        && !options.is_empty()
    {
        return Ok(options);
    }
    if data_tag.is_empty() {
        return Ok(Vec::new());
    }
    if let Some(cached) = cache.get(data_tag) {
        return Ok(cached.clone());
    }
    let query = form_query(&[("sign", data_tag)]);
    let value = client
        .xglckz_json(&format!(
            "api/sm-dynamic-form/proData/selectDataList?{query}"
        ))
        .await?;
    let mut options = Vec::new();
    if let Some(items) = value.get("data").and_then(Value::as_array) {
        for item in items {
            let label = item
                .get("LABEL")
                .or_else(|| item.get("label"))
                .or_else(|| item.get("MC"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned();
            let value = item
                .get("VALUE")
                .or_else(|| item.get("value"))
                .or_else(|| item.get("DM"))
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_default();
            if !label.is_empty() {
                options.push(BpmSchemaOption { value, label });
            }
        }
    }
    cache.insert(data_tag.to_owned(), options.clone());
    Ok(options)
}

fn parse_inline_options(value: Option<&Value>) -> Option<Vec<BpmSchemaOption>> {
    let cs = value?;
    let items = cs.get("dataSource").and_then(Value::as_array)?;
    let mut options = Vec::new();
    for item in items {
        let label = item
            .get("LABEL")
            .or_else(|| item.get("label"))
            .or_else(|| item.get("MC"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        let value = item
            .get("VALUE")
            .or_else(|| item.get("value"))
            .or_else(|| item.get("DM"))
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        if !label.is_empty() {
            options.push(BpmSchemaOption { value, label });
        }
    }
    Some(options)
}

fn unsupported_schema(title: &str, reason: &str) -> BpmFormSchema {
    BpmFormSchema {
        title: title.to_owned(),
        description: Some(reason.to_owned()),
        submit_label: "提交".to_owned(),
        fields: vec![BpmSchemaField {
            key: "__unsupported".to_owned(),
            label: "表单暂不支持原生办理".to_owned(),
            kind: "unsupported".to_owned(),
            required: false,
            placeholder: None,
            help: Some(reason.to_owned()),
            options: Vec::new(),
            max_length: None,
            accept: Vec::new(),
            max_size: None,
            multiple: None,
        }],
    }
}

async fn xglckz_schema(client: &EhallClient, card_url: &str) -> Result<BpmFormSchema> {
    let query_part = card_url
        .rsplit_once('?')
        .map(|(_, query)| query)
        .unwrap_or("");
    let process_id = url::form_urlencoded::parse(query_part.as_bytes())
        .into_owned()
        .find(|(key, _)| key == "processId")
        .map(|(_, value)| value)
        .context("学工流程卡片缺少 processId")?;
    let lcsqid = random_uuid();
    let params_query = form_query(&[
        ("lcid", &process_id),
        ("lcsqid", &lcsqid),
        ("bpmjdid", ""),
        ("isNewDocFlag", "true"),
    ]);
    let params = client
        .xglckz_json(&format!(
            "api/sm-bpm-expansion/processdefine/getProcessFormParams?{params_query}"
        ))
        .await
        .context("获取学工流程表单参数失败")?;
    let data = params.get("data").context("学工流程参数响应缺少 data")?;
    if let Some(code) = data.get("code").and_then(Value::as_str)
        && code != "1"
    {
        let message = data
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| params.get("message").and_then(Value::as_str))
            .unwrap_or("不明原因");
        bail!("学工流程不可用：{message}");
    }
    let process = data
        .get("processInfo")
        .context("学工流程参数缺少 processInfo")?;
    let apply = data
        .get("processApplyInfo")
        .context("学工流程参数缺少 processApplyInfo")?;
    let bdid = json_str(process, "bdid");
    if bdid.is_empty() {
        bail!("该学工流程未配置申请表单");
    }
    let title = {
        let name = json_str(process, "lcmc");
        if name.is_empty() {
            "填写表单".to_owned()
        } else {
            name
        }
    };
    let sqdxid = json_str(apply, "sqdxid");
    let lcsqid_server = json_str(apply, "lcsqid");
    let lcid = {
        let value = json_str(apply, "lcid");
        if value.is_empty() {
            process_id.clone()
        } else {
            value
        }
    };
    let pkid = json_str(apply, "stsqzjid");
    let rwid = json_str(data, "rwid");

    let zd_query = form_query(&[
        ("id", &sqdxid),
        ("bdid", &bdid),
        ("isExistMuitLayout", "0"),
        ("lcid", &lcid),
        ("lcslid", &lcsqid_server),
    ]);
    let zd = client
        .xglckz_json(&format!(
            "api/sm-dynamic-form/dynamicShow/queryZdflInfo?{zd_query}"
        ))
        .await
        .context("获取学工表单分类失败")?;
    let categories = zd
        .get("data")
        .and_then(|data| data.get("categoryList"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut fields: Vec<BpmSchemaField> = Vec::new();
    let mut used_keys: HashSet<String> = HashSet::new();
    let mut option_cache: HashMap<String, Vec<BpmSchemaOption>> = HashMap::new();
    for category in &categories {
        let flid = json_str(category, "flid");
        if flid.is_empty() {
            continue;
        }
        let field_query = form_query(&[
            ("id", &sqdxid),
            ("bdid", &bdid),
            ("type", "2"),
            ("zdflid", &flid),
            ("lcId", &lcid),
            ("lcsqid", &lcsqid_server),
            ("pkid", &pkid),
            ("rwid", &rwid),
        ]);
        let value = client
            .xglckz_json(&format!(
                "api/sm-dynamic-form/dynamicShow/queryBdzdInfo?{field_query}"
            ))
            .await
            .context("获取学工表单字段失败")?;
        let Some(items) = value.get("data").and_then(Value::as_array) else {
            continue;
        };
        for item in items {
            let visible = json_str(item, "sfxs");
            let editable = json_str(item, "sfbj");
            if visible == "0" || editable != "1" {
                continue;
            }
            let title = json_str(item, "title");
            let stlm = json_str(item, "stlm");
            if stlm.is_empty() {
                continue;
            }
            let raw_type = json_str(item, "bdkjlx").to_ascii_lowercase();
            let cs: Option<Value> = item
                .get("bdkjcs")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .and_then(|text| serde_json::from_str(text).ok());
            let required = json_str(item, "sfbt") == "1"
                || cs.as_ref().is_some_and(|c| json_bool(c, "required"));
            let mut kind = match raw_type.as_str() {
                "input" => "text".to_owned(),
                "inputnumber" => "number".to_owned(),
                "textarea" => "textarea".to_owned(),
                "select" => "select".to_owned(),
                "radio" => "radio".to_owned(),
                "checkbox" => "checkbox".to_owned(),
                "upload" => "upload".to_owned(),
                "date" => "date".to_owned(),
                "datetime" => "datetime".to_owned(),
                "" => {
                    if stlm.to_ascii_uppercase().contains("FJ")
                        || title.contains("附件")
                        || title.contains("上传")
                    {
                        "upload".to_owned()
                    } else {
                        "text".to_owned()
                    }
                }
                other => other.to_owned(),
            };
            let mut options = Vec::new();
            if matches!(kind.as_str(), "select" | "radio") {
                let data_tag = cs
                    .as_ref()
                    .and_then(|c| c.get("dataTag"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                options = xglckz_options(client, &mut option_cache, &data_tag, cs.as_ref())
                    .await
                    .unwrap_or_default();
                if options.is_empty() && kind == "select" {
                    kind = "dynamic_select".to_owned();
                }
            }
            if kind == "checkbox" {
                let multiple = cs
                    .as_ref()
                    .and_then(|c| c.get("defaultValue"))
                    .is_some_and(Value::is_array);
                if multiple {
                    kind = "checkbox_group".to_owned();
                }
            }
            let mut placeholder = cs
                .as_ref()
                .and_then(|c| c.get("placeholder"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned);
            let max_length = cs
                .as_ref()
                .and_then(|c| c.get("maxLength"))
                .and_then(|v| {
                    v.as_u64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                })
                .map(|v| v as usize);
            let current = item
                .get("value")
                .and_then(|v| match v {
                    Value::String(s) => Some(s.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    _ => None,
                })
                .unwrap_or_default();
            let mut help = json_tooltip(item);
            if matches!(kind.as_str(), "text" | "textarea" | "number")
                && !current.is_empty()
                && placeholder.is_none()
            {
                placeholder = Some(current.clone());
                if help.is_none() {
                    help = Some("已预填当前值，可修改".to_owned());
                }
            }
            if matches!(kind.as_str(), "select" | "radio")
                && !current.is_empty()
                && let Some(pos) = options.iter().position(|o| o.value == current)
                && pos > 0
            {
                let item = options.remove(pos);
                options.insert(0, item);
            }
            let key = if used_keys.insert(stlm.clone()) {
                stlm
            } else {
                let mut n = 2usize;
                loop {
                    let candidate = format!("{stlm}__{n}");
                    if used_keys.insert(candidate.clone()) {
                        break candidate;
                    }
                    n += 1;
                }
            };
            let is_upload = kind == "upload";
            fields.push(BpmSchemaField {
                key,
                label: if title.is_empty() {
                    json_str(item, "stlm")
                } else {
                    title
                },
                kind,
                required,
                placeholder,
                help,
                options,
                max_length,
                accept: if is_upload {
                    accepted_attachment_extensions()
                } else {
                    Vec::new()
                },
                max_size: is_upload.then_some(MAX_ATTACHMENT_SIZE),
                multiple: is_upload.then_some(true),
            });
        }
    }
    if fields.is_empty() {
        fields.push(BpmSchemaField {
            key: "__confirm_submit".to_owned(),
            label: "确认提交申请".to_owned(),
            kind: "checkbox".to_owned(),
            required: true,
            placeholder: None,
            help: Some("该事项无需填写字段，勾选后提交".to_owned()),
            options: Vec::new(),
            max_length: None,
            accept: Vec::new(),
            max_size: None,
            multiple: None,
        });
    }
    Ok(BpmFormSchema {
        title,
        description: None,
        submit_label: "提交".to_owned(),
        fields,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_attachment_filename_and_ids() {
        assert!(attachment_extension_allowed("材料.PDF"));
        assert!(attachment_extension_allowed("a.jpg"));
        assert!(!attachment_extension_allowed("a.exe"));
        assert!(!attachment_extension_allowed("noext"));
        assert_eq!(sanitize_filename("../dir/材料.pdf"), "材料.pdf");
        assert_eq!(sanitize_filename("C:\\tmp\\a b.txt"), "a b.txt");

        let value = json!(["att_1", "att_2", 3, ""]);
        assert_eq!(
            attachment_ids_from_values(Some(&value)),
            vec!["att_1", "att_2"]
        );
        let single = json!("att_9");
        assert_eq!(attachment_ids_from_values(Some(&single)), vec!["att_9"]);
        assert!(attachment_ids_from_values(None).is_empty());
    }

    #[test]
    fn parses_bpm_submit_response() {
        let ok = parse_bpm_submit_response(
            r#"{"msg":"文档成功给环节用户处理!","Status":"ok"}"#,
            Some("doc1".to_owned()),
        );
        assert!(ok.ok);
        assert_eq!(ok.instance_id.as_deref(), Some("doc1"));
        assert_eq!(ok.message.as_deref(), Some("文档成功给环节用户处理!"));

        let fail = parse_bpm_submit_response(
            r#"{"msg":"流程状态不允许提交","Status":"error"}"#,
            Some("doc1".to_owned()),
        );
        assert!(!fail.ok);
        assert_eq!(fail.message.as_deref(), Some("流程状态不允许提交"));

        let raw = parse_bpm_submit_response("<html>login</html>", None);
        assert!(!raw.ok);
        assert!(raw.message.unwrap_or_default().contains("提交失败"));
    }

    #[test]
    fn normalizes_tabs_and_cards() {
        let my_page = json!([{
            "id":"bsdt","name":"办事大厅",
            "sort":[{"id":"c1","name":"一网通办类"}]
        }]);
        let affairs = json!({"data":{"rows":[
            {"id":"a1","name":"政审","departmentName":"学生处",
             "types":[{"id":"c1","name":"一网通办类"}],
             "processId":"p1","url":"https://ehall/bpm","heatTotal":3,"isCollect":1},
            {"id":"a2","name":"智慧树","types":[{"id":"c2","name":"业务应用类"}],
             "processId":null,"phoneUrl":"https://zhsoc"}
        ]}});
        let tabs = parse_tabs(&my_page);
        let cards = parse_cards(&affairs, &tabs);
        assert_eq!(tabs.len(), 1);
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].tab, "bsdt");
        assert_eq!(cards[0].kind, "form");
        assert_eq!(cards[1].kind, "link");
        assert_eq!(cards[1].url.as_deref(), Some("https://zhsoc"));
    }
}
