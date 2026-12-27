//! Linkey BPM 表单（ehall `/bpm/r?...`）的 HTML 解析、schema 归一化与提交序列化。
//!
//! 只依赖表单 HTML 本身，不联网；服务层负责取页面、缓存 `WF_DocUnid` 并按
//! `submit_pairs` 的结果 POST 回去。

use anyhow::{Result, bail};
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::HashSet;

/// BPM 附件上传页（R_S004_B002）允许的扩展名（小写去重）。
pub const ATTACHMENT_EXTENSIONS: &[&str] = &[
    "ceb", "cebx", "doc", "docx", "gif", "jpeg", "jpg", "mp3", "mp4", "pdf", "png", "ppt", "pptx",
    "rar", "rtf", "tif", "tiff", "txt", "wps", "xls", "xlsx", "zip", "xml",
];
/// 单文件上限（与前端契约一致：10MB）。
pub const MAX_ATTACHMENT_SIZE: u64 = 10 * 1024 * 1024;

pub fn accepted_attachment_extensions() -> Vec<String> {
    ATTACHMENT_EXTENSIONS
        .iter()
        .map(|ext| (*ext).to_owned())
        .collect()
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct BpmSchemaOption {
    pub value: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct BpmSchemaField {
    pub key: String,
    pub label: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<BpmSchemaOption>,
    #[serde(rename = "maxLength", skip_serializing_if = "Option::is_none")]
    pub max_length: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accept: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multiple: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BpmFormSchema {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub submit_label: String,
    pub fields: Vec<BpmSchemaField>,
}

impl BpmFormSchema {
    pub fn has_unsupported(&self) -> bool {
        const KNOWN: &[&str] = &[
            "text",
            "textarea",
            "number",
            "select",
            "radio",
            "checkbox",
            "date",
            "datetime",
            "datetime-local",
            "upload",
        ];
        self.fields
            .iter()
            .any(|field| !KNOWN.contains(&field.kind.as_str()))
    }
}

#[derive(Debug, Clone)]
pub struct BpmForm {
    pub schema: BpmFormSchema,
    pub doc_unid: String,
    pub process_id: String,
    pub current_node_id: String,
    pub current_node_name: String,
    controls: Vec<Control>,
    next_nodes: Vec<NextNode>,
    has_next_select: bool,
}

#[derive(Debug, Clone)]
struct NextNode {
    id: String,
    label: String,
    checked: bool,
    users: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlKind {
    Text,
    Textarea,
    SelectSingle,
    SelectMultiple,
    Radio,
    Checkbox,
}

#[derive(Debug, Clone)]
struct SelectOption {
    value: String,
    label: String,
    selected: bool,
    disabled: bool,
}

#[derive(Debug, Clone)]
struct Control {
    kind: ControlKind,
    name: String,
    value: String,
    checked: bool,
    disabled: bool,
    options: Vec<SelectOption>,
    /// 对应 schema 字段 key；`None` 表示隐藏/只读/流程内部控件，按默认值序列化。
    schema_key: Option<String>,
    /// radio/checkbox 分组用的字段 key；`None` 表示不参与用户输入。
    group_key: Option<String>,
}

#[derive(Debug, Clone)]
enum Child {
    Node(usize),
    Text(String),
}

#[derive(Debug, Clone)]
struct Node {
    tag: String,
    attrs: Vec<(String, String)>,
    children: Vec<Child>,
    parent: Option<usize>,
}

struct Document {
    nodes: Vec<Node>,
}

impl Document {
    fn parse(html: &str) -> Self {
        let mut doc = Self {
            nodes: vec![Node {
                tag: "#root".to_owned(),
                attrs: Vec::new(),
                children: Vec::new(),
                parent: None,
            }],
        };
        let bytes = html.as_bytes();
        let mut i = 0usize;
        let mut stack = vec![0usize];
        while i < bytes.len() {
            if bytes[i] == b'<' {
                if html[i..].starts_with("<!--") {
                    if let Some(end) = html[i + 4..].find("-->") {
                        i += 4 + end + 3;
                    } else {
                        break;
                    }
                    continue;
                }
                if html[i..].starts_with("<!") || html[i..].starts_with("<?") {
                    if let Some(end) = html[i..].find('>') {
                        i += end + 1;
                    } else {
                        break;
                    }
                    continue;
                }
                if html[i..].starts_with("</") {
                    let Some(end) = html[i..].find('>') else {
                        break;
                    };
                    let name = html[i + 2..i + end]
                        .trim()
                        .trim_end_matches('/')
                        .to_ascii_lowercase();
                    if let Some(pos) = stack.iter().rposition(|&id| doc.nodes[id].tag == name)
                        && pos > 0
                    {
                        stack.truncate(pos);
                    }
                    i += end + 1;
                    continue;
                }
                // start tag
                let (tag, attrs, self_closing, next) = parse_tag(html, i);
                if tag.is_empty() {
                    i += 1;
                    continue;
                }
                let parent = *stack.last().unwrap_or(&0);
                let id = doc.nodes.len();
                doc.nodes.push(Node {
                    tag: tag.clone(),
                    attrs,
                    children: Vec::new(),
                    parent: Some(parent),
                });
                doc.nodes[parent].children.push(Child::Node(id));
                i = next;
                if tag == "script" || tag == "style" {
                    let lower = html[i..].to_ascii_lowercase();
                    let close = format!("</{tag}");
                    if let Some(end) = lower.find(&close) {
                        let after = html[i + end..].find('>').map(|p| i + end + p + 1);
                        i = after.unwrap_or(bytes.len());
                    } else {
                        i = bytes.len();
                    }
                    continue;
                }
                if !self_closing && !is_void(&tag) {
                    stack.push(id);
                }
                continue;
            }
            let next = html[i..].find('<').map(|p| i + p).unwrap_or(bytes.len());
            let raw = &html[i..next];
            if !raw.is_empty() {
                let text = decode_entities(raw);
                let parent = *stack.last().unwrap_or(&0);
                doc.nodes[parent].children.push(Child::Text(text));
            }
            i = next;
        }
        doc
    }

    fn attr(&self, id: usize, key: &str) -> Option<&str> {
        self.nodes[id]
            .attrs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn has_attr(&self, id: usize, key: &str) -> bool {
        self.nodes[id].attrs.iter().any(|(k, _)| k == key)
    }

    fn text(&self, id: usize) -> String {
        let mut out = String::new();
        self.collect_text(id, &mut out);
        collapse_ws(&out)
    }

    fn collect_text(&self, id: usize, out: &mut String) {
        let node = &self.nodes[id];
        if node.tag == "script" || node.tag == "style" {
            return;
        }
        if node.tag == "br" {
            out.push(' ');
            return;
        }
        for child in &node.children {
            match child {
                Child::Text(text) => out.push_str(text),
                Child::Node(child_id) => self.collect_text(*child_id, out),
            }
        }
    }

    fn ancestors(&self, mut id: usize) -> Vec<usize> {
        let mut out = Vec::new();
        while let Some(parent) = self.nodes[id].parent {
            out.push(parent);
            id = parent;
        }
        out
    }

    fn in_subtree(&self, id: usize, predicate: impl Fn(usize) -> bool) -> bool {
        if predicate(id) {
            return true;
        }
        self.ancestors(id).into_iter().any(predicate)
    }

    fn all_nodes(&self) -> Vec<usize> {
        (0..self.nodes.len()).collect()
    }
}

fn is_void(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn parse_tag(html: &str, start: usize) -> (String, Vec<(String, String)>, bool, usize) {
    let bytes = html.as_bytes();
    let mut i = start + 1;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let name_start = i;
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' && bytes[i] != b'/'
    {
        i += 1;
    }
    let tag = html[name_start..i].to_ascii_lowercase();
    let mut attrs = Vec::new();
    let mut self_closing = false;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'>' {
            i += 1;
            break;
        }
        if bytes[i] == b'/' {
            self_closing = true;
            i += 1;
            continue;
        }
        let key_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let key = html[key_start..i].to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                let val_start = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                value = decode_entities(&html[val_start..i]);
                if i < bytes.len() {
                    i += 1;
                }
            } else {
                let val_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                value = decode_entities(&html[val_start..i]);
            }
        }
        if !key.is_empty() {
            attrs.push((key, value));
        }
    }
    (tag, attrs, self_closing, i)
}

fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '&' {
            let rest: String = chars[i + 1..chars.len().min(i + 12)].iter().collect();
            if let Some(semi) = rest.find(';') {
                let entity = &rest[..semi];
                let decoded = match entity {
                    "nbsp" => Some(' '),
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" | "#39" => Some('\''),
                    "ldquo" => Some('“'),
                    "rdquo" => Some('”'),
                    "lsquo" => Some('‘'),
                    "rsquo" => Some('’'),
                    "middot" => Some('·'),
                    "hellip" => Some('…'),
                    "mdash" => Some('—'),
                    "ndash" => Some('–'),
                    _ => {
                        if let Some(hex) = entity
                            .strip_prefix("#x")
                            .or_else(|| entity.strip_prefix("#X"))
                        {
                            u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
                        } else if let Some(dec) = entity.strip_prefix('#') {
                            dec.parse::<u32>().ok().and_then(char::from_u32)
                        } else {
                            None
                        }
                    }
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    i += semi + 2;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_label(text: &str) -> String {
    let text = collapse_ws(text);
    let text = text
        .trim_end_matches('*')
        .trim_end_matches('：')
        .trim_end_matches(':')
        .trim();
    text.to_owned()
}

impl BpmForm {
    pub fn parse(html: &str) -> Result<Self> {
        if !html.contains("linkeyform") {
            bail!("不是 BPM 表单页面");
        }
        let doc = Document::parse(html);
        let form_id = doc
            .all_nodes()
            .into_iter()
            .find(|&id| {
                doc.nodes[id].tag == "form"
                    && (doc.attr(id, "id") == Some("linkeyform")
                        || doc.attr(id, "name") == Some("linkeyform"))
            })
            .ok_or_else(|| anyhow::anyhow!("缺少 linkeyform 表单"))?;
        let input_value = |name: &str| -> String {
            doc.all_nodes()
                .into_iter()
                .find(|&id| {
                    doc.nodes[id].tag == "input"
                        && (doc.attr(id, "name") == Some(name) || doc.attr(id, "id") == Some(name))
                })
                .and_then(|id| doc.attr(id, "value"))
                .unwrap_or_default()
                .to_owned()
        };
        let doc_unid = input_value("WF_DocUnid");
        let process_id = input_value("WF_Processid");
        let current_node_id = input_value("WF_CurrentNodeid");
        let current_node_name = input_value("WF_CurrentNodeName");

        let title = doc
            .all_nodes()
            .into_iter()
            .find(|&id| doc.nodes[id].tag == "title")
            .map(|id| clean_label(&doc.text(id)))
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| "填写表单".to_owned());

        let in_approval = |id: usize| -> bool {
            doc.in_subtree(id, |node| {
                doc.attr(node, "id") == Some("ApprovalForm")
                    || doc.attr(node, "id") == Some("BottomToolbar")
                    || doc.attr(node, "id") == Some("BottomForm")
            })
        };
        let mut controls: Vec<Control> = Vec::new();
        let mut field_controls: Vec<(String, usize)> = Vec::new(); // schema key -> control index (first)
        let mut schema_fields: Vec<BpmSchemaField> = Vec::new();
        let mut used_keys: HashSet<String> = HashSet::new();
        let mut radio_first: std::collections::HashMap<String, (String, usize)> =
            std::collections::HashMap::new();
        let mut checkbox_first: std::collections::HashMap<String, (String, usize, usize)> =
            std::collections::HashMap::new();
        let mut attachment_index = 0usize;

        for id in doc.all_nodes() {
            let tag = doc.nodes[id].tag.as_str();
            if tag == "iframe" && !in_approval(id) {
                let src = doc.attr(id, "src").unwrap_or_default();
                if src.contains("R_S004_B002")
                    || doc
                        .attr(id, "name")
                        .is_some_and(|n| n.starts_with("fileframe_"))
                {
                    attachment_index += 1;
                    let mut name = doc
                        .attr(id, "name")
                        .unwrap_or_default()
                        .trim_start_matches("fileframe_")
                        .to_owned();
                    if name.is_empty() {
                        name = query_param(src, "FdName").unwrap_or_default();
                    }
                    let fd_name = if name.is_empty() {
                        format!("file{attachment_index}")
                    } else {
                        name
                    };
                    let prev_label =
                        label_before_control(&doc, id).filter(|label| !label.is_empty());
                    let title = doc
                        .attr(id, "title")
                        .map(clean_label)
                        .filter(|title| !title.is_empty() && title != "null");
                    let prev_used = prev_label.as_ref().is_some_and(|label| {
                        schema_fields.iter().any(|field| &field.label == label)
                    });
                    let label = if let Some(label) = prev_label.as_ref().filter(|_| !prev_used) {
                        label.clone()
                    } else {
                        title.or(prev_label).unwrap_or_else(|| "附件".to_owned())
                    };
                    let key = unique_key(&mut used_keys, format!("__file_{fd_name}"));
                    let required = attachment_required(html, &current_node_id, &fd_name);
                    schema_fields.push(BpmSchemaField {
                        key,
                        label,
                        kind: "upload".to_owned(),
                        required,
                        placeholder: None,
                        help: None,
                        options: Vec::new(),
                        max_length: None,
                        accept: accepted_attachment_extensions(),
                        max_size: Some(MAX_ATTACHMENT_SIZE),
                        multiple: Some(true),
                    });
                }
                continue;
            }
            if !matches!(tag, "input" | "select" | "textarea") {
                continue;
            }
            // must be inside form
            if !doc.ancestors(id).contains(&form_id) {
                continue;
            }
            let input_type = doc.attr(id, "type").unwrap_or("").to_ascii_lowercase();
            if matches!(
                input_type.as_str(),
                "button" | "submit" | "reset" | "image" | "file"
            ) {
                continue;
            }
            let name = doc.attr(id, "name").unwrap_or("").trim().to_owned();
            let disabled = doc.has_attr(id, "disabled");
            let style = doc.attr(id, "style").unwrap_or("").to_ascii_lowercase();
            let hidden_style = style.contains("display:none")
                || style.contains("display: none")
                || style.contains("visibility:hidden")
                || style.contains("visibility: hidden");
            let raw_hidden = input_type == "hidden";
            let workflow_name = name.starts_with("WF_")
                || name.starts_with("transaction")
                || name == "NODEID"
                || name == "subject";
            let mut control = Control {
                kind: ControlKind::Text,
                name: name.clone(),
                value: String::new(),
                checked: doc.has_attr(id, "checked"),
                disabled,
                options: Vec::new(),
                schema_key: None,
                group_key: None,
            };
            match tag {
                "input" => match input_type.as_str() {
                    "radio" => {
                        control.kind = ControlKind::Radio;
                        control.value = doc.attr(id, "value").unwrap_or("").to_owned();
                        control.group_key = Some(format!("radio:{name}"));
                    }
                    "checkbox" => {
                        control.kind = ControlKind::Checkbox;
                        control.value = doc.attr(id, "value").unwrap_or("on").to_owned();
                        control.group_key = Some(format!("checkbox:{name}"));
                    }
                    _ => {
                        control.kind = ControlKind::Text;
                        control.value = doc.attr(id, "value").unwrap_or("").to_owned();
                    }
                },
                "textarea" => {
                    control.kind = ControlKind::Textarea;
                    control.value = raw_textarea_value(&doc, id);
                }
                "select" => {
                    let multiple = doc.has_attr(id, "multiple");
                    control.kind = if multiple {
                        ControlKind::SelectMultiple
                    } else {
                        ControlKind::SelectSingle
                    };
                    let options = doc.nodes[id]
                        .children
                        .iter()
                        .filter_map(|child| match child {
                            Child::Node(opt_id) if doc.nodes[*opt_id].tag == "option" => {
                                let value = doc
                                    .attr(*opt_id, "value")
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| doc.text(*opt_id));
                                let label = doc.text(*opt_id);
                                Some(SelectOption {
                                    value,
                                    label,
                                    selected: doc.has_attr(*opt_id, "selected"),
                                    disabled: doc.has_attr(*opt_id, "disabled"),
                                })
                            }
                            _ => None,
                        })
                        .collect();
                    control.options = options;
                    control.value = doc.attr(id, "value").unwrap_or("").to_owned();
                }
                _ => {}
            }

            let expose = !workflow_name
                && !raw_hidden
                && !hidden_style
                && !name.is_empty()
                && !in_approval(id);

            if expose {
                match control.kind {
                    ControlKind::Radio => {
                        if let Some((key, _)) = radio_first.get(&name).cloned() {
                            control.schema_key = Some(key.clone());
                            control.group_key = Some(key);
                        } else {
                            let key = unique_key(&mut used_keys, name.clone());
                            control.schema_key = Some(key.clone());
                            control.group_key = Some(key.clone());
                            let label = label_before_control(&doc, id)
                                .filter(|l| !l.is_empty())
                                .unwrap_or_else(|| name.clone());
                            let required = option_required(&doc, id);
                            field_controls.push((key.clone(), controls.len()));
                            radio_first.insert(name.clone(), (key.clone(), controls.len()));
                            // options built below after collecting group; stash first idx
                            schema_fields.push(BpmSchemaField {
                                key,
                                label,
                                kind: "radio".to_owned(),
                                required,
                                placeholder: None,
                                help: None,
                                options: Vec::new(),
                                max_length: None,
                                accept: Vec::new(),
                                max_size: None,
                                multiple: None,
                            });
                        }
                    }
                    ControlKind::Checkbox => {
                        if let Some((key, _first_cidx, _count)) = checkbox_first.get(&name).cloned()
                        {
                            control.schema_key = Some(key.clone());
                            control.group_key = Some(key);
                            // count updated below
                        } else {
                            let key = unique_key(&mut used_keys, name.clone());
                            control.schema_key = Some(key.clone());
                            control.group_key = Some(key.clone());
                            let label = label_before_control(&doc, id)
                                .filter(|l| !l.is_empty())
                                .unwrap_or_else(|| name.clone());
                            let required = option_required(&doc, id);
                            let is_single = count_checkbox_group(&doc, &name) == 1;
                            let first_cidx = controls.len();
                            checkbox_first.insert(name.clone(), (key.clone(), first_cidx, 1));
                            field_controls.push((key.clone(), first_cidx));
                            schema_fields.push(BpmSchemaField {
                                key,
                                label,
                                kind: if is_single {
                                    "checkbox".to_owned()
                                } else {
                                    "checkbox_group".to_owned()
                                },
                                required,
                                placeholder: None,
                                help: if is_single {
                                    None
                                } else {
                                    Some("多选复选框暂不支持原生填写".to_owned())
                                },
                                options: Vec::new(),
                                max_length: None,
                                accept: Vec::new(),
                                max_size: None,
                                multiple: None,
                            });
                        }
                    }
                    _ => {
                        // 同名非 radio/checkbox 字段（如 datetime 起止两个 input）拆成独立 key
                        let key = unique_key(&mut used_keys, name.clone());
                        control.schema_key = Some(key.clone());
                        let label = label_before_control(&doc, id)
                            .filter(|l| !l.is_empty())
                            .unwrap_or_else(|| name.clone());
                        let required = text_required(&doc, id);
                        let options = if control.kind == ControlKind::SelectSingle
                            || control.kind == ControlKind::SelectMultiple
                        {
                            control
                                .options
                                .iter()
                                .map(|o| BpmSchemaOption {
                                    value: o.value.clone(),
                                    label: o.label.clone(),
                                })
                                .collect()
                        } else {
                            Vec::new()
                        };
                        let data_options = doc.attr(id, "data-options").unwrap_or("");
                        let lower_options = data_options.to_ascii_lowercase();
                        let kind = match control.kind {
                            ControlKind::Textarea => "textarea".to_owned(),
                            ControlKind::SelectSingle => {
                                let only_placeholder = control
                                    .options
                                    .iter()
                                    .all(|o| o.value.is_empty() && o.disabled);
                                let only_placeholder = only_placeholder
                                    || (control.options.len() <= 1
                                        && control.options.iter().all(|o| o.value.is_empty()));
                                if lower_options.contains("url:") || only_placeholder {
                                    "dynamic_select".to_owned()
                                } else {
                                    "select".to_owned()
                                }
                            }
                            ControlKind::SelectMultiple => "multi_select".to_owned(),
                            ControlKind::Text => {
                                let class =
                                    doc.attr(id, "class").unwrap_or("").to_ascii_lowercase();
                                let exttype =
                                    doc.attr(id, "exttype").unwrap_or("").to_ascii_lowercase();
                                if class.contains("easyui-datetimebox") || exttype == "datetime" {
                                    "datetime".to_owned()
                                } else if class.contains("easyui-datebox") || exttype == "date" {
                                    "date".to_owned()
                                } else {
                                    "text".to_owned()
                                }
                            }
                            _ => "text".to_owned(),
                        };
                        let default_value = control.value.clone();
                        let has_default = !default_value.is_empty()
                            && !matches!(kind.as_str(), "select" | "dynamic_select");
                        let mut placeholder = None;
                        let mut help = None;
                        if has_default {
                            placeholder = Some(default_value.clone());
                            help = Some("已预填默认值，留空将使用默认值".to_owned());
                        }
                        let mut options = options;
                        if kind == "select"
                            && has_default_selected(&control.options)
                            && let Some(pos) = control.options.iter().position(|o| o.selected)
                            && pos > 0
                            && pos < options.len()
                        {
                            let item = options.remove(pos);
                            options.insert(0, item);
                        }
                        field_controls.push((key.clone(), controls.len()));
                        schema_fields.push(BpmSchemaField {
                            key,
                            label,
                            kind,
                            required: if has_default { false } else { required },
                            placeholder,
                            help,
                            options,
                            max_length: None,
                            accept: Vec::new(),
                            max_size: None,
                            multiple: None,
                        });
                    }
                }
            }
            controls.push(control);
        }

        // 补齐 radio/checkbox 组 options（并保持 DOM 顺序）
        for field in &mut schema_fields {
            if field.kind != "radio" && field.kind != "checkbox" && field.kind != "checkbox_group" {
                continue;
            }
            let Some(first_idx) = field_controls
                .iter()
                .find(|(key, _)| key == &field.key)
                .map(|(_, idx)| *idx)
            else {
                continue;
            };
            let first_name = controls[first_idx].name.clone();
            let kind = controls[first_idx].kind;
            let mut options: Vec<BpmSchemaOption> = Vec::new();
            let mut default_checked: Option<String> = None;
            for node_id in doc.all_nodes() {
                if doc.nodes[node_id].tag != "input" {
                    continue;
                }
                if doc.attr(node_id, "name") != Some(first_name.as_str()) {
                    continue;
                }
                let itype = doc.attr(node_id, "type").unwrap_or("").to_ascii_lowercase();
                if (kind == ControlKind::Radio && itype != "radio")
                    || (kind == ControlKind::Checkbox && itype != "checkbox")
                {
                    continue;
                }
                if in_approval(node_id) || !doc.ancestors(node_id).contains(&form_id) {
                    continue;
                }
                let value = if kind == ControlKind::Checkbox {
                    doc.attr(node_id, "value").unwrap_or("on").to_owned()
                } else {
                    doc.attr(node_id, "value").unwrap_or("").to_owned()
                };
                let label = option_label(&doc, node_id, &value);
                if doc.has_attr(node_id, "checked") && default_checked.is_none() {
                    default_checked = Some(value.clone());
                }
                options.push(BpmSchemaOption {
                    value,
                    label: if label.is_empty() {
                        "选项".to_owned()
                    } else {
                        label
                    },
                });
            }
            if kind == ControlKind::Radio
                && let Some(default) = default_checked
                && let Some(pos) = options.iter().position(|o| o.value == default)
                && pos > 0
            {
                let item = options.remove(pos);
                options.insert(0, item);
            }
            field.options = options;
        }

        // 动态表格（网页端 JS 逐行添加课程等）前端暂不支持
        if let Some(dyn_id) = doc
            .all_nodes()
            .into_iter()
            .find(|&id| doc.nodes[id].tag == "table" && doc.attr(id, "id") == Some("dynamicTable"))
        {
            let label = doc
                .all_nodes()
                .into_iter()
                .find(|&id| {
                    doc.nodes[id].tag == "strong"
                        && doc.in_subtree(id, |node| node == dyn_id)
                        && !doc.text(id).is_empty()
                })
                .map(|id| doc.text(id))
                .or_else(|| {
                    doc.nodes[dyn_id]
                        .children
                        .iter()
                        .find_map(|child| match child {
                            Child::Node(cid) => {
                                let text = doc.text(*cid);
                                (!text.is_empty()).then_some(text)
                            }
                            _ => None,
                        })
                })
                .unwrap_or_else(|| "动态表格".to_owned());
            schema_fields.push(BpmSchemaField {
                key: unique_key(&mut used_keys, "__dynamic_table".to_owned()),
                label,
                kind: "dynamic_table".to_owned(),
                required: false,
                placeholder: None,
                help: Some("动态表格暂不支持原生填写，请在网页版办理".to_owned()),
                options: Vec::new(),
                max_length: None,
                accept: Vec::new(),
                max_size: None,
                multiple: None,
            });
        }

        if schema_fields.is_empty() {
            let key = unique_key(&mut used_keys, "__confirm_submit".to_owned());
            schema_fields.push(BpmSchemaField {
                key,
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

        let (next_nodes, has_next_select) = parse_next_nodes(&doc, &form_id, &in_approval);

        let schema = BpmFormSchema {
            title,
            description: None,
            submit_label: "提交".to_owned(),
            fields: schema_fields,
        };
        Ok(Self {
            schema,
            doc_unid,
            process_id,
            current_node_id,
            current_node_name,
            controls,
            next_nodes,
            has_next_select,
        })
    }

    /// 按前端提交的 `values` 生成 `application/x-www-form-urlencoded` 键值对。
    pub fn submit_pairs(&self, values: &Map<String, Value>) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        for control in &self.controls {
            if control.disabled || control.name.is_empty() {
                continue;
            }
            if control.name == "WF_NextNodeSelect"
                || control.name == "WF_NextNodeid"
                || control.name == "WF_NextUserList"
                || control.name == "WF_Action"
            {
                continue;
            }
            match control.kind {
                ControlKind::Radio => {
                    if control.name.starts_with("WF_") {
                        if control.checked {
                            out.push((control.name.clone(), control.value.clone()));
                        }
                        continue;
                    }
                    if let Some(key) = &control.schema_key {
                        if let Some(Value::String(selected)) = values.get(key) {
                            if &control.value == selected {
                                out.push((control.name.clone(), control.value.clone()));
                            }
                        } else if control.checked {
                            out.push((control.name.clone(), control.value.clone()));
                        }
                    } else if control.checked {
                        out.push((control.name.clone(), control.value.clone()));
                    }
                }
                ControlKind::Checkbox => {
                    if let Some(key) = &control.schema_key {
                        let checked = values
                            .get(key)
                            .and_then(Value::as_bool)
                            .unwrap_or(control.checked);
                        if checked {
                            out.push((control.name.clone(), control.value.clone()));
                        }
                    } else if control.checked {
                        out.push((control.name.clone(), control.value.clone()));
                    }
                }
                ControlKind::SelectSingle => {
                    let mut selected: Option<String> = None;
                    if let Some(key) = &control.schema_key
                        && let Some(value) = values.get(key)
                    {
                        selected = value_to_string(value);
                    }
                    if selected.is_none() {
                        selected = control
                            .options
                            .iter()
                            .find(|o| o.selected)
                            .or_else(|| control.options.iter().find(|o| !o.disabled))
                            .map(|o| o.value.clone());
                    }
                    if let Some(value) = selected {
                        out.push((control.name.clone(), value));
                    } else {
                        out.push((control.name.clone(), control.value.clone()));
                    }
                }
                ControlKind::SelectMultiple => {
                    for option in &control.options {
                        if option.selected && !option.disabled {
                            out.push((control.name.clone(), option.value.clone()));
                        }
                    }
                }
                ControlKind::Textarea | ControlKind::Text => {
                    let value = if let Some(key) = &control.schema_key {
                        let supplied = values.get(key).and_then(value_to_string);
                        match supplied {
                            Some(text) if !text.is_empty() || control.value.is_empty() => text,
                            _ if !control.value.is_empty() => control.value.clone(),
                            _ => supplied.unwrap_or_default(),
                        }
                    } else {
                        control.value.clone()
                    };
                    out.push((control.name.clone(), value));
                }
            }
        }

        // 流程下一环节（选择节点与处理人）
        if self.has_next_select {
            if let Some(node) = self.choose_next_node(values) {
                out.push(("WF_NextNodeid".to_owned(), node.id.clone()));
                out.push(("WF_NextNodeSelect".to_owned(), node.id.clone()));
                let users = node
                    .users
                    .iter()
                    .map(|user| format!("{user}${}", node.id))
                    .collect::<Vec<_>>()
                    .join(",");
                out.push(("WF_NextUserList".to_owned(), users));
            }
        } else {
            for control in &self.controls {
                if (control.name == "WF_NextNodeid" || control.name == "WF_NextUserList")
                    && !control.value.is_empty()
                {
                    out.push((control.name.clone(), control.value.clone()));
                }
            }
        }
        out.push(("WF_Action".to_owned(), "EndUserTask".to_owned()));
        out
    }

    fn choose_next_node(&self, values: &Map<String, Value>) -> Option<&NextNode> {
        if self.next_nodes.is_empty() {
            return None;
        }
        if let Some(node) = self.next_nodes.iter().find(|node| node.checked) {
            return Some(node);
        }
        // 政审类表单：JS 按政治面貌在“团员 / 非团员”间选审批节点
        if let Some(Value::String(zzmm)) = values.get("ZZMM") {
            let label = self
                .schema
                .fields
                .iter()
                .find(|field| field.key == "ZZMM")
                .and_then(|field| field.options.iter().find(|o| &o.value == zzmm))
                .map(|o| o.label.clone())
                .unwrap_or_default();
            let want_member = label.contains("团员") && !label.contains("非团员");
            let want_non_member = label.contains("党员") || label.contains("群众");
            if want_member
                && let Some(node) = self
                    .next_nodes
                    .iter()
                    .find(|node| node.label.contains("团员") && !node.label.contains("非团员"))
            {
                return Some(node);
            }
            if want_non_member
                && let Some(node) = self
                    .next_nodes
                    .iter()
                    .find(|node| node.label.contains("非团员"))
            {
                return Some(node);
            }
        }
        self.next_nodes
            .iter()
            .find(|node| !node.users.is_empty())
            .or_else(|| self.next_nodes.first())
    }
}

fn query_param(url: &str, key: &str) -> Option<String> {
    let query = url.split_once('?').map(|(_, query)| query)?;
    url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
}

fn attachment_required(html: &str, current_node_id: &str, fd_name: &str) -> bool {
    let Some(start) = html.find("function formonsubmit()") else {
        return false;
    };
    let body = &html[start..];
    let end = body
        .find("function SaveDocumentCallBack")
        .unwrap_or(body.len());
    let body = &body[..end];
    let needle = format!("#{fd_name}");
    let mut search_from = 0usize;
    while let Some(rel) = body[search_from..].find(&needle) {
        let pos = search_from + rel;
        search_from = pos + needle.len();
        let before_start = pos.saturating_sub(260);
        let before = &body[before_start..pos];
        if let Some(wf_rel) = before.rfind("WF_CurrentNodeid") {
            let tail = &before[wf_rel..];
            if let Some(eq_rel) = tail.find("==") {
                let after_eq = tail[eq_rel + 2..]
                    .trim_start()
                    .trim_start_matches('=')
                    .trim_start();
                let quote = after_eq.chars().next();
                if let Some(q) = quote
                    && (q == '"' || q == '\'')
                    && let Some(close) = after_eq[1..].find(q)
                {
                    let node = &after_eq[1..1 + close];
                    if node == current_node_id {
                        return true;
                    }
                    continue;
                }
            }
            continue;
        }
        return true;
    }
    false
}

fn parse_next_nodes(
    doc: &Document,
    form_id: &usize,
    in_approval: &impl Fn(usize) -> bool,
) -> (Vec<NextNode>, bool) {
    let mut nodes: Vec<NextNode> = Vec::new();
    let mut has_next_select = false;
    for id in doc.all_nodes() {
        if doc.nodes[id].tag != "input" {
            continue;
        }
        let input_type = doc.attr(id, "type").unwrap_or("").to_ascii_lowercase();
        if input_type != "radio" && input_type != "checkbox" {
            continue;
        }
        if doc.attr(id, "name") != Some("WF_NextNodeSelect") {
            continue;
        }
        if !doc.ancestors(id).contains(form_id) || !in_approval(id) {
            continue;
        }
        has_next_select = true;
        let node_id = doc.attr(id, "value").unwrap_or("").to_owned();
        if node_id.is_empty() {
            continue;
        }
        let label = option_label(doc, id, &node_id);
        let mut users: Vec<String> = Vec::new();
        // 优先复选框（页面按复选框模式展示/提交）
        for check_id in doc.all_nodes() {
            if doc.nodes[check_id].tag != "input" {
                continue;
            }
            if doc
                .attr(check_id, "type")
                .map(|t| t.eq_ignore_ascii_case("checkbox"))
                != Some(true)
            {
                continue;
            }
            if doc.attr(check_id, "name") == Some(format!("WF_NodeOption_{node_id}").as_str())
                && doc.has_attr(check_id, "checked")
                && let Some(value) = doc.attr(check_id, "value")
                && !value.is_empty()
            {
                users.push(value.to_owned());
            }
        }
        if users.is_empty() {
            for select_id in doc.all_nodes() {
                if doc.nodes[select_id].tag != "select" {
                    continue;
                }
                if doc.attr(select_id, "name") != Some(format!("WF_{node_id}").as_str()) {
                    continue;
                }
                for child in &doc.nodes[select_id].children {
                    if let Child::Node(opt_id) = child
                        && doc.nodes[*opt_id].tag == "option"
                        && doc.has_attr(*opt_id, "selected")
                        && let Some(value) = doc.attr(*opt_id, "value")
                        && !value.is_empty()
                    {
                        users.push(value.to_owned());
                    }
                }
            }
        }
        nodes.push(NextNode {
            id: node_id,
            label,
            checked: doc.has_attr(id, "checked"),
            users,
        });
    }
    (nodes, has_next_select)
}

fn raw_textarea_value(doc: &Document, id: usize) -> String {
    let mut out = String::new();
    for child in &doc.nodes[id].children {
        if let Child::Text(text) = child {
            out.push_str(text);
        }
    }
    out
}

fn unique_key(used: &mut HashSet<String>, base: String) -> String {
    if used.insert(base.clone()) {
        return base;
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{base}__{n}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        n += 1;
    }
}

fn label_before_control(doc: &Document, id: usize) -> Option<String> {
    let mut cur = id;
    let td = loop {
        if doc.nodes[cur].tag == "td" || doc.nodes[cur].tag == "th" {
            break Some(cur);
        }
        match doc.nodes[cur].parent {
            Some(parent) => cur = parent,
            None => break None,
        }
    }?;
    let parent = doc.nodes[td].parent?;
    let siblings = &doc.nodes[parent].children;
    let pos = siblings.iter().position(|child| match child {
        Child::Node(node_id) => *node_id == td,
        _ => false,
    })?;
    for child in siblings[..pos].iter().rev() {
        if let Child::Node(node_id) = child
            && (doc.nodes[*node_id].tag == "td" || doc.nodes[*node_id].tag == "th")
        {
            let text = clean_label(&doc.text(*node_id));
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

fn option_label(doc: &Document, id: usize, _value: &str) -> String {
    // 1) 同一个父节点内：input 后面的文本 / 下一个控件之前
    if let Some(parent) = doc.nodes[id].parent {
        let children = &doc.nodes[parent].children;
        if let Some(pos) = children.iter().position(|child| match child {
            Child::Node(node_id) => *node_id == id,
            _ => false,
        }) {
            let mut after = String::new();
            for child in &children[pos + 1..] {
                match child {
                    Child::Text(text) => after.push_str(text),
                    Child::Node(node_id) => {
                        let tag = doc.nodes[*node_id].tag.as_str();
                        if matches!(tag, "input" | "select" | "textarea") {
                            break;
                        }
                        after.push_str(&doc.text(*node_id));
                    }
                }
            }
            let after = clean_label(&after);
            if !after.is_empty() {
                return after;
            }
            let mut before = String::new();
            let mut saw_control = false;
            for child in children[..pos].iter().rev() {
                match child {
                    Child::Text(text) => before.insert_str(0, text),
                    Child::Node(node_id) => {
                        let tag = doc.nodes[*node_id].tag.as_str();
                        if matches!(tag, "input" | "select" | "textarea") {
                            saw_control = true;
                            break;
                        }
                        if matches!(tag, "p" | "div" | "tr") {
                            break;
                        }
                    }
                }
            }
            let before = if saw_control {
                String::new()
            } else {
                clean_label(&before)
            };
            if !before.is_empty() {
                return before;
            }
        }
    }
    // 2) 显式 <label for=id>
    if let Some(input_id) = doc.attr(id, "id") {
        for node_id in doc.all_nodes() {
            if doc.nodes[node_id].tag == "label" && doc.attr(node_id, "for") == Some(input_id) {
                let text = clean_label(&doc.text(node_id));
                if !text.is_empty() {
                    return text;
                }
            }
        }
    }
    // 3) 祖先 <label> 的文本
    let mut cur = id;
    while let Some(parent) = doc.nodes[cur].parent {
        if doc.nodes[parent].tag == "label" {
            let text = clean_label(&doc.text(parent));
            if !text.is_empty() {
                return text;
            }
        }
        cur = parent;
    }
    String::new()
}

fn count_checkbox_group(doc: &Document, name: &str) -> usize {
    doc.all_nodes()
        .into_iter()
        .filter(|&id| {
            doc.nodes[id].tag == "input"
                && doc
                    .attr(id, "type")
                    .is_some_and(|t| t.eq_ignore_ascii_case("checkbox"))
                && doc.attr(id, "name") == Some(name)
        })
        .count()
}

fn data_options_lower(doc: &Document, id: usize) -> String {
    doc.attr(id, "data-options")
        .unwrap_or("")
        .to_ascii_lowercase()
        .replace(' ', "")
}

fn text_required(doc: &Document, id: usize) -> bool {
    data_options_lower(doc, id).contains("required:true")
}

fn option_required(doc: &Document, id: usize) -> bool {
    let opts = data_options_lower(doc, id);
    opts.contains("required:true") || opts.contains("notnull[")
}

fn has_default_selected(options: &[SelectOption]) -> bool {
    options.iter().any(|o| o.selected)
}

fn value_to_string(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Bool(b) => Some(if *b {
            "true".to_owned()
        } else {
            "false".to_owned()
        }),
        Value::Number(n) => Some(n.to_string()),
        other => Some(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SAMPLE: &str = r#"<!DOCTYPE html><html><head><title>测试审批表</title></head><body>
<form action='' method='post' name='linkeyform' id='linkeyform'>
<table class="linkeytable"><tbody>
<tr><td>代申请人工号</td><td><input style="display:none" name="GH" id="GH" value="2024001"/><span>2024001</span></td></tr>
<tr><td>学号</td><td><input data-options="required:true" name="XH" value=""/><input name="NODEID" type="hidden" value=""/></td></tr>
<tr><td>申请事由</td><td><textarea data-options="required:true" name="SQSY"></textarea></td></tr>
<tr><td>类型</td><td><select name="ZSLB"><option value="a">甲</option><option value="b">乙</option></select></td></tr>
<tr><td>联系电话</td><td><input data-options="required:true" name="LXDH" value="138-0000-0000"/></td></tr>
<tr><td>是否消耗品</td><td><input type="radio" name="SFXHP" value="是"/>是<input type="radio" name="SFXHP" value="否"/>否</td></tr>
<tr><td>政治面貌</td><td><select name="ZZMM"><option value="1">群众</option><option value="2">共青团员</option><option value="3">中共党员</option></select></td></tr>
<tr><td>日期</td><td><input class="easyui-datebox" name="RQ" value=""/></td></tr>
<tr><td>附件</td><td><iframe name="fileframe_file1" src="rule?wf_num=R_S004_B002&FdName=file1"></iframe></td></tr>
</tbody></table>
<div id="ApprovalForm">
<table class="Approvaltable">
<tr id="UserTr_Node0"><td>下一步</td><td><input type="radio" name="WF_NextNodeSelect" value="T10003"/><label for="WF_NextNodeSelect_T10003">团员</label><input type="radio" name="WF_NextNodeSelect" value="T10004"/><label for="WF_NextNodeSelect_T10004">非团员</label></td></tr>
<tr id="UserTr_T10003"><td>二级学院团委书记</td><td><select name="WF_T10003" multiple="multiple"><option value="2378#036" selected>张三</option></select><div><input name="WF_NodeOption_T10003" type="checkbox" value="2378#036" checked></div></td></tr>
<tr id="UserTr_T10004"><td>学院负责审批老师</td><td><select name="WF_T10004" multiple="multiple"><option value="2024#036" selected>李四</option></select><div><input name="WF_NodeOption_T10004" type="checkbox" value="2024#036" checked></div></td></tr>
</table></div>
<div style="display:none">
<input name="WF_DocUnid" value="doc123"/>
<input name="WF_Processid" value="proc123"/>
<input id="WF_CurrentNodeid" name="WF_CurrentNodeid" value="T10002"/>
<input name="WF_NextNodeid" id="WF_NextNodeid" value=""/>
<input name="WF_NextUserList" id="WF_NextUserList" value=""/>
<input name="WF_Remark" id="WF_Remark" value=""/>
</div>
</form></body></html>"#;

    #[test]
    fn parses_schema_with_types_and_unsupported() {
        let form = BpmForm::parse(SAMPLE).unwrap();
        assert_eq!(form.schema.title, "测试审批表");
        let keys: Vec<&str> = form.schema.fields.iter().map(|f| f.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "XH",
                "SQSY",
                "ZSLB",
                "LXDH",
                "SFXHP",
                "ZZMM",
                "RQ",
                "__file_file1"
            ]
        );
        let by_key = |key: &str| form.schema.fields.iter().find(|f| f.key == key).unwrap();
        assert_eq!(by_key("XH").kind, "text");
        assert!(by_key("XH").required);
        assert_eq!(by_key("SQSY").kind, "textarea");
        assert_eq!(by_key("ZSLB").kind, "select");
        assert_eq!(by_key("ZSLB").options.len(), 2);
        // 预填字段不再强制前端必填，并带 placeholder
        assert!(!by_key("LXDH").required);
        assert_eq!(by_key("LXDH").placeholder.as_deref(), Some("138-0000-0000"));
        assert_eq!(by_key("SFXHP").kind, "radio");
        assert_eq!(
            by_key("SFXHP")
                .options
                .iter()
                .map(|o| (o.value.as_str(), o.label.as_str()))
                .collect::<Vec<_>>(),
            vec![("是", "是"), ("否", "否")]
        );
        assert_eq!(by_key("RQ").kind, "date");
        let upload = by_key("__file_file1");
        assert_eq!(upload.kind, "upload");
        assert!(!upload.required);
        assert!(upload.accept.iter().any(|ext| ext == "pdf"));
        assert_eq!(upload.max_size, Some(MAX_ATTACHMENT_SIZE));
        assert_eq!(upload.multiple, Some(true));
        // upload 现在由 /attachments 支持，不再算 unsupported
        assert!(!form.schema.has_unsupported());
    }

    #[test]
    fn submit_pairs_serialize_values_hidden_and_next_node() {
        let form = BpmForm::parse(SAMPLE).unwrap();
        let values = json!({
            "XH": "2640243101",
            "SQSY": "测试事由",
            "ZSLB": "b",
            "LXDH": "",
            "SFXHP": "是",
            "ZZMM": "2",
            "RQ": "2026-12-26"
        });
        let pairs = form.submit_pairs(values.as_object().unwrap());
        let get = |name: &str| {
            pairs
                .iter()
                .filter(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(get("GH"), vec!["2024001"]);
        assert_eq!(get("WF_DocUnid"), vec!["doc123"]);
        assert_eq!(get("WF_Processid"), vec!["proc123"]);
        assert_eq!(get("WF_CurrentNodeid"), vec!["T10002"]);
        assert_eq!(get("XH"), vec!["2640243101"]);
        assert_eq!(get("SQSY"), vec!["测试事由"]);
        assert_eq!(get("ZSLB"), vec!["b"]);
        assert_eq!(get("LXDH"), vec!["138-0000-0000"]);
        assert_eq!(get("SFXHP"), vec!["是"]);
        assert_eq!(get("ZZMM"), vec!["2"]);
        // 共青团员 → 团员节点
        assert_eq!(get("WF_NextNodeid"), vec!["T10003"]);
        assert_eq!(get("WF_NextNodeSelect"), vec!["T10003"]);
        assert_eq!(get("WF_NextUserList"), vec!["2378#036$T10003"]);
        assert_eq!(get("WF_Action"), vec!["EndUserTask"]);
    }

    #[test]
    fn non_member_routes_to_non_member_node() {
        let form = BpmForm::parse(SAMPLE).unwrap();
        let values = json!({"ZZMM": "1"});
        let pairs = form.submit_pairs(values.as_object().unwrap());
        assert!(pairs.contains(&("WF_NextNodeid".into(), "T10004".into())));
        assert!(pairs.contains(&("WF_NextUserList".into(), "2024#036$T10004".into())));
    }

    #[test]
    fn attachment_required_follows_current_node_condition() {
        let html = SAMPLE.replace(
            "</form>",
            r##"<script>
function formonsubmit(){
  var WF_CurrentNodeid = $("#WF_CurrentNodeid").val();
  if(WF_CurrentNodeid == "T10002"){
    if($("#file1").html().search("1.")==-1){ return false; }
  }
}
function SaveDocumentCallBack(){}
</script></form>"##,
        );
        let form = BpmForm::parse(&html).unwrap();
        let upload = form
            .schema
            .fields
            .iter()
            .find(|f| f.key == "__file_file1")
            .unwrap();
        assert!(upload.required);

        let other_node = SAMPLE.replace(
            "</form>",
            r##"<script>
function formonsubmit(){
  var WF_CurrentNodeid = $("#WF_CurrentNodeid").val();
  if(WF_CurrentNodeid == "T10003"){
    if($("#file1").html().search("1.")==-1){ return false; }
  }
}
function SaveDocumentCallBack(){}
</script></form>"##,
        );
        let form = BpmForm::parse(&other_node).unwrap();
        let upload = form
            .schema
            .fields
            .iter()
            .find(|f| f.key == "__file_file1")
            .unwrap();
        assert!(!upload.required);
    }

    #[test]
    fn duplicate_text_names_get_unique_schema_keys_and_both_submit() {
        let html = SAMPLE.replace(
            "<tr><td>日期</td><td><input class=\"easyui-datebox\" name=\"RQ\" value=\"\"/></td></tr>",
            "<tr><td>日期</td><td><input class=\"easyui-datebox\" name=\"RQ\" value=\"\"/>至<input class=\"easyui-datebox\" name=\"RQ\" value=\"\"/></td></tr>",
        );
        let form = BpmForm::parse(&html).unwrap();
        let keys: Vec<&str> = form
            .schema
            .fields
            .iter()
            .filter(|f| f.key.starts_with("RQ"))
            .map(|f| f.key.as_str())
            .collect();
        assert_eq!(keys, vec!["RQ", "RQ__2"]);
        let values = json!({"RQ": "2026-01-01", "RQ__2": "2026-01-02"});
        let pairs = form.submit_pairs(values.as_object().unwrap());
        let rq: Vec<&str> = pairs
            .iter()
            .filter(|(k, _)| k == "RQ")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(rq, vec!["2026-01-01", "2026-01-02"]);
    }
}
