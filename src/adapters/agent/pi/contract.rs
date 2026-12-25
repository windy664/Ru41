use crate::{
    domain::{AgentResult, MAX_RESULT_MEDIA, error::Ru41Error},
    ports::channel::{MediaKind, MediaRef},
};
use anyhow::Result;
use serde_json::Value;

/// 从模型输出里取出**旧形态契约对象**（带 summary 字段的 JSON）。
///
/// 现在只在 `pick_full_report`（前一条消息里有完整正文）里用：兼容模型把答案写进
/// `{"summary": …}` 的习惯。主交付路径不再要求这种信封。
fn extract_contract_json(text: &str) -> Option<(&str, String)> {
    let mut offset = 0usize;
    while let Some(found) = text[offset..].find('{') {
        let start = offset + found;
        let Some(end) = balanced_object_end(text, start) else {
            offset = start + 1;
            continue;
        };
        let candidate = &text[start..=end];
        if let Ok(value) = serde_json::from_str::<Value>(candidate)
            && let Some(summary) = value.get("summary").and_then(|v| v.as_str())
        {
            return Some((candidate, unwrap_summary(summary)));
        }
        offset = end + 1;
    }
    None
}

/// 契约里的 summary 可能**又被包了一层** ```json 围栏
/// （2026-11-18 课堂笔记实测：模型输出
/// `{"summary": "```json\n{\"summary\": \"## 本次笔记要点…\"}\n```"}`）。
/// 那时直接投递会把**原始 JSON** 发给用户（用户看到的是一坨带转义的 JSON）。
/// 这里先剥围栏、再取内层的 summary。
///
/// 但要保守：围栏之外还有正经散文 → 那是报告里**引用**的代码片段，不能动。
fn unwrap_summary(summary: &str) -> String {
    let mut current = summary.trim().to_owned();
    // 最多剥三层，防自我嵌套。
    for _ in 0..3 {
        let Some(json) = fenced_json(&current) else {
            break;
        };
        // 围栏之外还剩下一堆正文 → 说明这是报告里引用的片段，别剥。
        if current.replace(json, "").chars().count() > 20 {
            break;
        }
        let Ok(value) = serde_json::from_str::<Value>(json) else {
            break;
        };
        let Some(inner) = value.get("summary").and_then(|v| v.as_str()) else {
            break;
        };
        let inner = inner.trim().to_owned();
        if inner.is_empty() {
            break;
        }
        current = inner;
    }
    current
}

/// 取 ```json … ``` 围栏里的 JSON 文本（语言标记 json/javascript 都认）。
fn fenced_json(text: &str) -> Option<&str> {
    let start = text.find("```")?;
    let after = text[start + 3..].trim_start();
    // 围栏的语言标记（json / javascript…）到第一个空白为止
    let idx = after.find(char::is_whitespace)?;
    let after = after[idx..].trim_start();
    let end = after.find("```")?;
    Some(after[..end].trim())
}

/// 从 `start`（一个 `{`）开始找配平的 `}`，返回它的位置。
fn balanced_object_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0_usize;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, byte) in bytes.iter().enumerate().skip(start) {
        let ch = *byte as char;
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(offset);
                }
            }
            _ => {}
        }
    }
    None
}

/// 整段文本本身就是一个 ``` 围栏时，返回围栏正文。
fn fenced_body(text: &str) -> Option<&str> {
    let text = text.trim();
    if !text.starts_with("```") || !text.ends_with("```") || text.len() < 6 {
        return None;
    }
    let after = &text[3..];
    let newline = after.find('\n')?;
    let body = after[newline + 1..].trim_end();
    let body = body.strip_suffix("```")?.trim();
    Some(body)
}

/// 对象之后只允许空白、代码围栏、分隔线——才算「结尾处的信封」。
///
/// 正文中间的 JSON 示例不算：**不能因为交付物里引用了一段 JSON 就把它挖掉**。
fn is_envelope_tail(tail: &str) -> bool {
    tail.lines().all(|line| {
        let line = line.trim();
        line.is_empty()
            || line == "---"
            || line
                .strip_prefix("```")
                .is_some_and(|rest| rest.trim().is_empty())
    })
}

/// 整段文本就是一份带 `summary` 的 JSON（裸对象或被 ```json 围栏包住）。
///
/// 这不是提示词要求的形态——codex 的 `--output-schema` 仍这样交，老提示词下的
/// pi 也还会这么写；两种都认，但不再要求模型这么写。
fn whole_contract(text: &str) -> Option<(String, Vec<MediaRef>)> {
    let fenced = fenced_body(text);
    for candidate in [Some(text.trim()), fenced].into_iter().flatten() {
        if candidate.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(candidate) else {
            continue;
        };
        let Some(summary) = value.get("summary").and_then(|v| v.as_str()) else {
            continue;
        };
        return Some((
            unwrap_summary(summary),
            parse_media_list(value.get("media")),
        ));
    }
    None
}

/// 正文 + **结尾处**一份带 `summary` 的 JSON：把信封剥掉，交付正文。
///
/// 只认结尾：模型习惯性在最后补一段 `{"summary": …}`。正文中间的同形 JSON
/// 是报告内容（接口示例、配置片段），必须原样留着。
fn trailing_contract(text: &str) -> Option<(String, Vec<MediaRef>)> {
    let mut starts: Vec<usize> = text.match_indices('{').map(|(at, _)| at).collect();
    starts.reverse();
    for start in starts {
        let Some(end) = balanced_object_end(text, start) else {
            continue;
        };
        if !is_envelope_tail(&text[end + 1..]) {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(&text[start..=end]) else {
            continue;
        };
        let Some(contract_summary) = value.get("summary").and_then(|v| v.as_str()) else {
            continue;
        };
        let summary = unwrap_summary(contract_summary);
        let prose = clean_contract_prose(&text[..start]);
        let prose_len = prose.chars().count();
        // 散文本身像交付物（或比信封里的摘要还长）→ 散文才是答案；
        // 否则（没有正文，或只是一句「我已拿到所需信息」）交信封里的 summary。
        let summary_len = summary.chars().count();
        let body =
            if prose_len >= 20 && (looks_like_deliverable(&prose) || prose_len >= summary_len) {
                prose
            } else {
                summary
            };
        return Some((body, parse_media_list(value.get("media"))));
    }
    None
}

/// 取一条 assistant 消息里的全部文本块。
pub(super) fn message_text(message: &Value) -> String {
    let mut text = String::new();
    for block in message["content"].as_array().into_iter().flatten() {
        if block["type"] == "text"
            && let Some(chunk) = block["text"].as_str()
        {
            text.push_str(chunk);
        }
    }
    strip_thinking(&text).to_owned()
}

/// 剥掉**思考段**，只留真正的交付内容。
///
/// 2026-11-23 实测（MiniMax-M3 / anthropic-messages 接口）：模型把思考过程和
/// 契约 JSON 放在**同一个 text block**里：
///
/// ```text
/// I'll evaluate these candidates ... Write it out.</think>{"summary": "# AI / CS 日报…"}
/// ```
///
/// 闭标记里夹着 **U+200B 零宽字符**（`</` + U+200B + `mm:think>`）——等宽匹配
/// 剥不掉，于是整段思考被当成正文候选；思考又比真正的日报长 → 契约层
/// 「散文更长就以散文为准」的兜底把**思考过程**推给了用户（11-22、11-23 的日报）。
///
/// 规则：
/// - 有闭标记 → 闭标记**之前**全是思考，丢掉（开标记有时已被适配器剥掉）；
/// - 只有开标记 → 思考到结尾，后面没有正文，返回空（让契约层判「没正文」重试，
///   好过把思考发出去）；
/// - 都没有 → 原样返回。
fn strip_thinking(text: &str) -> &str {
    static CLOSE_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let close_re = CLOSE_RE.get_or_init(|| {
        regex::Regex::new(r"</[\u{200b}\u{200c}\u{200d}\u{feff}\u{2060}]*(?:mm:)?think>")
            .expect("闭标记正则")
    });
    if let Some(matched) = close_re.find(text) {
        return &text[matched.end()..];
    }
    static OPEN_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let open_re =
        OPEN_RE.get_or_init(|| regex::Regex::new(r"<\u{feff}?think").expect("开标记正则"));
    if open_re.is_match(text) {
        // 只有开标记：思考一直延续到结尾，后面没有正文 → 交白卷
        // （上层会判「没有正文」让任务重试，好过把思考推给用户）
        return "";
    }
    text
}

/// 剥掉正文前的**英文思考前言**。
///
/// 2026-11-22 实测（必报播报员）：模型先写一句英文思考，紧接着就是中文播报稿：
///
/// ```text
/// I'll compose the full broadcast for all four mandatory items, …
/// 🚨 必报 4 条
/// ```
///
/// → 用户收到的日报开头多一句英文。
///
/// 判据刻意收紧：**只在开头那段确实是「第一人称思考句」时才剥**
/// （I'll / let me / we need to / I'm going to …），而且要求那段是纯 ASCII。
/// 正常的英文交付物（"In this paper, we show…"）不受影响。
fn strip_english_preamble(text: &str) -> &str {
    let trimmed = text.trim_start();
    let para = trimmed.split("\n\n").next().unwrap_or_default().trim();
    if para.is_empty() || !para.is_ascii() {
        return text;
    }
    static THINKING: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let thinking = THINKING.get_or_init(|| {
        regex::Regex::new(
            r"(?i)\b(i'?ll|i am going to|i'?m going to|let me|we need to|i should|i will|thinking|first,? let)\b",
        )
        .expect("前言判据正则")
    });
    if !thinking.is_match(para) {
        return text;
    }
    // 剥掉第一段（及它后面的空行）；后面没有内容就别动（交白卷不如交原文）
    match trimmed.find("\n\n") {
        Some(end) if !trimmed[end + 2..].trim().is_empty() => &trimmed[end + 2..],
        _ => text,
    }
}

/// 挑出「完整正文」候选：模型把报告写在前面一条消息里，最后一条 JSON 的
/// summary 反而是压缩版时，返回那份正文（2026-11-06 晚报实测）。
///
/// 判定要保守：正文得明显更长（2 倍以上）且本身就是一份像样的交付物，
/// 否则宁可交付 summary——压缩摘要也是模型自己的选择。
pub(super) fn pick_full_report(candidates: &[String], summary: &str) -> Option<String> {
    let summary_len = summary.trim().chars().count();
    let best = candidates
        .iter()
        .filter(|c| {
            c.trim().chars().count() > summary_len.saturating_mul(2)
                && c.trim().chars().count() > 800
        })
        .max_by_key(|c| c.trim().chars().count())?;
    // 正文本身得像交付物：带 Markdown 标题或分节，否则可能只是过程絮叨。
    let looks_like_report = best.starts_with('#')
        || best.contains("\n## ")
        || best.contains("\n- **")
        || best.contains("\n### ");
    if !looks_like_report {
        return None;
    }
    // 报告候选也可能是「正文 + 契约 JSON」：这里同样剥掉信封，
    // 否则 parse_agent_result 已清理的最终消息会被这个兜底重新弄脏。
    let body = match extract_contract_json(best) {
        Some((contract, summary)) => {
            let prose = clean_contract_prose(&best.replace(contract, ""));
            if prose.chars().count() >= 20 {
                prose
            } else {
                summary
            }
        }
        None => best.trim().to_owned(),
    };
    Some(body)
}

/// 散文是否像一份交付物：有 Markdown 结构（标题、列表、表格）才算。
/// 一句「我已拿到所需信息」不是交付物，只是模型的过场话。
fn looks_like_deliverable(text: &str) -> bool {
    text.contains("\n#")
        || text.contains("\n- ")
        || text.contains("\n* ")
        || text.contains("\n1. ")
        || text.contains("|---")
        || text.contains("\n**")
}

/// 契约 JSON 只是信封：挖掉它以后，把包它的 Markdown 代码围栏与前置分隔线也去掉。
/// 不能只 trim 末尾的 ```——那会把开头的 ```json 留成用户可见的尾巴。
fn clean_contract_prose(text: &str) -> String {
    fn is_fence(line: &str) -> bool {
        line.trim().strip_prefix("```").is_some_and(|lang| {
            lang.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        })
    }
    let mut lines: Vec<&str> = text.trim().lines().collect();
    while lines.first().is_some_and(|line| is_fence(line)) {
        lines.remove(0);
    }
    // 围栏之间往往隔着空行，所以空行、围栏、分隔线要交替清理到稳定为止。
    loop {
        while lines.last().is_some_and(|line| line.trim().is_empty()) {
            lines.pop();
        }
        if lines
            .last()
            .is_some_and(|line| is_fence(line) || line.trim() == "---")
        {
            lines.pop();
            continue;
        }
        break;
    }
    lines.join("\n").trim().to_owned()
}

/// 认出「机器消费的指令围栏」交付物。
///
/// 底座交回的是一段围栏（```ru41-organize …```），里面装的是给宿主/插件
/// **执行**的指令，没有 `summary` 字段——这是契约如此，不是模型跑偏。
/// 2026-11-22 实测：收件箱整理任务因此被判「Pi result must be JSON with
/// summary」，重试 9 次后放弃，四个文件一直躺在收件箱里。
///
/// 认的条件：围栏语言已登记在 `domain::fence::INSTRUCTION_FENCES`，且围栏正文
/// 是一份 JSON 对象。没登记的围栏（论文日报的 ru41-screen 等）仍按原口径判契约不符。
fn instruction_fence_payload(text: &str) -> Option<String> {
    let fence_start = text.find("```")?;
    let after = &text[fence_start + 3..];
    let lang_end = after.find(char::is_whitespace)?;
    let lang = after[..lang_end].trim();
    if !crate::domain::fence::INSTRUCTION_FENCES.contains(&lang) {
        return None;
    }
    let rest = &after[lang_end..];
    let body_rel = rest.trim_start();
    let body_end = body_rel.find("```")?;
    let body = body_rel[..body_end].trim();
    let value = serde_json::from_str::<Value>(body).ok()?;
    if !value.is_object() {
        return None;
    }
    let body_abs = fence_start + 3 + lang_end + (rest.len() - body_rel.len());
    let close = body_abs + body_end;
    // 后面还有别的围栏 → 不是单份指令交付物，交给原口径。
    if text[close + 3..].contains("```") {
        return None;
    }
    Some(text[fence_start..close + 3].trim().to_owned())
}

/// 交付物是不是「机器消费的指令围栏」——这类交付物不许被正文兜底替换：
/// 指令围栏是给插件执行的，正文兜底会把指令换成一段叙述，插件就解析不到了。
pub(super) fn is_instruction_deliverable(text: &str) -> bool {
    instruction_fence_payload(text.trim()).is_some()
}

pub(super) fn parse_agent_result(text: &str) -> Result<AgentResult> {
    // 先剥思考段（MiniMax-M3 把思考和正文放在同一个 text block 里，
    // 2026-11-23 实测）——不剥的话思考会被当成交付物推给用户。
    let text = strip_thinking(text);
    let text = strip_english_preamble(text);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(Ru41Error::InvalidOutput("Pi produced an empty result".into()).into());
    }
    // 「机器消费的指令围栏」：交付物是给宿主/插件执行的指令（ru41-organize 等），
    // 收下整段围栏，前面的过场话不带进去。
    if let Some(payload) = instruction_fence_payload(trimmed) {
        let result = AgentResult {
            summary: payload,
            media: Vec::new(),
        };
        result.validate().map_err(Ru41Error::InvalidOutput)?;
        return Ok(result);
    }
    // 兼容：整段就是一份带 summary 的 JSON（codex `--output-schema` 与老提示词
    // 下的 pi）。提示词已不再要求这个形态，但两种都认。
    if let Some((summary, media)) = whole_contract(trimmed) {
        let result = AgentResult { summary, media };
        result.validate().map_err(Ru41Error::InvalidOutput)?;
        return Ok(result);
    }
    // 兼容：正文 + 结尾处一段契约 JSON（模型习惯性收尾）。剥掉信封留正文。
    if let Some((summary, media)) = trailing_contract(trimmed) {
        let result = AgentResult { summary, media };
        result.validate().map_err(Ru41Error::InvalidOutput)?;
        return Ok(result);
    }
    // 默认：这段文本就是交付物。报告里引用的 JSON 片段原样保留，不做任何挖补。
    Ok(AgentResult {
        summary: trimmed.to_owned(),
        media: Vec::new(),
    })
}

/// 底座最终 JSON 里的媒体列表。
///
/// 两种写法都认：字符串（路径）、对象（kind/source/filename）。
/// kind 缺省按扩展名猜；相对路径由 worker 按运行目录解析。
fn parse_media_list(value: Option<&Value>) -> Vec<MediaRef> {
    let Some(items) = value.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    items
        .iter()
        .take(MAX_RESULT_MEDIA)
        .filter_map(|item| {
            let (kind, source, filename) = match item {
                Value::String(s) => (None, s.trim().to_owned(), None),
                Value::Object(map) => {
                    let source = map
                        .get("source")
                        .or_else(|| map.get("path"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().to_owned())?;
                    let kind = map
                        .get("kind")
                        .and_then(|v| v.as_str())
                        .and_then(parse_media_kind);
                    let filename = map
                        .get("filename")
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty());
                    (kind, source, filename)
                }
                _ => return None,
            };
            if source.is_empty() {
                return None;
            }
            let kind = kind.unwrap_or_else(|| guess_media_kind(&source));
            let mut media = MediaRef::new(kind, source);
            media.filename = filename;
            Some(media)
        })
        .collect()
}

/// "image"/"video"/"voice"/"file"（大小写不敏感）。
fn parse_media_kind(raw: &str) -> Option<MediaKind> {
    match raw.to_ascii_lowercase().as_str() {
        "image" => Some(MediaKind::Image),
        "video" => Some(MediaKind::Video),
        "voice" | "audio" => Some(MediaKind::Voice),
        "file" => Some(MediaKind::File),
        _ => None,
    }
}

/// 缺省媒体类型：按扩展名猜。
fn guess_media_kind(source: &str) -> MediaKind {
    let ext = source
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" => MediaKind::Image,
        "mp4" | "mov" | "mkv" | "webm" => MediaKind::Video,
        "amr" | "silk" | "wav" | "mp3" | "m4a" => MediaKind::Voice,
        _ => MediaKind::File,
    }
}

#[cfg(test)]
mod tests {
    use super::{MediaKind, is_instruction_deliverable, parse_agent_result, pick_full_report};

    /// 2026-11-23 线上日报的真实形态：MiniMax-M3 把思考段和契约 JSON 放在
    /// **同一个 text block**里，闭标记里夹着 U+200B 零宽字符。
    ///
    /// 之前思考段比真正的日报正文更长 → 契约层「散文更长就以散文为准」的
    /// 兜底把**思考过程**当成交付物推给了用户（11-22、11-23 的日报都这样）。
    #[test]
    fn thinking_prefix_is_stripped_before_delivery() {
        let thinking = "I'll evaluate these candidates against the user's focus areas.\n\n             **Analysis of the candidate list (58 items):**\n\nMost entries are low-signal...\n\n             Write it out.";
        let digest = "# AI / CS 日报 · 2026-11-23\n\n从 58 条候选里挑出 3 条值得看的。";
        let raw = format!("{thinking}</\u{200b}mm:think>{{\"summary\": {digest:?}}}");

        // 契约解析：交付的必须是日报正文，不是思考
        let result = parse_agent_result(&raw).expect("应能解析出契约");
        assert_eq!(result.summary, digest, "交付的必须是正文，不是思考过程");
        assert!(!result.summary.contains("evaluate these candidates"));

        // 裸 JSON（没有契约包裹）也要剥掉思考
        let bare = format!("{thinking}</\u{200b}mm:think>\n{digest}");
        let result = parse_agent_result(&bare).expect("应能解析出正文");
        assert!(
            result.summary.contains("AI / CS 日报"),
            "{}",
            result.summary
        );
        assert!(!result.summary.contains("evaluate these candidates"));
    }

    /// 2026-11-22 实测（必报播报员）：模型先写一句英文思考，紧接着中文正文，
    /// **没有 think 标记**。这一句也要剥掉。
    #[test]
    fn english_thinking_preamble_is_stripped() {
        let raw = "I'll compose the full broadcast for all four mandatory items.\n\n\
                   🚨 必报 4 条\n\n## 1. CVE-2026-125294 …";
        let result = parse_agent_result(raw).expect("应能解析出正文");
        assert!(
            result.summary.starts_with("🚨 必报 4 条"),
            "{}",
            result.summary
        );
        assert!(
            !result.summary.contains("I'll compose"),
            "{}",
            result.summary
        );
    }

    /// 正常的英文交付物**不能**被剥（判据要收紧，别误伤）。
    #[test]
    fn normal_english_delivery_is_kept() {
        let raw = "In this paper, we show that the approach scales.\n\n1. Introduction\n2. Method";
        let result = parse_agent_result(raw).expect("应能解析出正文");
        assert!(
            result.summary.starts_with("In this paper"),
            "{}",
            result.summary
        );
    }

    /// 只有开标记、没有闭标记 → 后面没有正文，返回空（让上层判「没正文」重试），
    /// 好过把思考推给用户。
    #[test]
    fn unterminated_thinking_yields_nothing() {
        let raw = "<think>I'm still thinking... and then some";
        let result = parse_agent_result(raw);
        assert!(result.is_err(), "没正文就不该当成交付物");
    }

    /// 契约里的 summary 又被包了一层 ```json 围栏时，要剥到内层，
    /// 否则投递出去的是原始 JSON 而不是 Markdown（2026-11-18 课堂笔记实测）。
    #[test]
    fn unwraps_a_fenced_contract_inside_the_summary() {
        let inner = "## 本次笔记要点\n\n- 费马引理\n- 罗尔定理";
        // 模型的双层包裹：{"summary": "```json\n{\"summary\": \"## …\"}\n```"}
        let fenced = format!(
            "```json\n{}\n```",
            serde_json::to_string(&serde_json::json!({ "summary": inner })).unwrap()
        );
        let text = serde_json::json!({ "summary": fenced }).to_string();
        let result = parse_agent_result(&text).expect("应能解析出契约");
        assert_eq!(result.summary, inner);
        assert!(!result.summary.contains("```json"), "{}", result.summary);
    }

    /// 报告正文里**引用**的 JSON 代码片段不能被剥掉。
    #[test]
    fn keeps_a_json_snippet_that_is_part_of_a_report() {
        let report =
            "## 配置示例\n\n这段 JSON 要留着：\n\n```json\n{\"a\": 1}\n```\n\n后面还有说明。";
        let text = serde_json::json!({ "summary": report }).to_string();
        let result = parse_agent_result(&text).expect("应能解析出契约");
        assert!(result.summary.contains("\"a\": 1"), "{}", result.summary);
        assert!(
            result.summary.contains("后面还有说明"),
            "{}",
            result.summary
        );
    }

    /// 模型先写完整报告、最后一条 JSON 只给压缩摘要时，交付完整报告。
    #[test]
    fn picks_full_report_over_compressed_summary() {
        let report = format!(
            "# 今日机会雷达（2026-11-06）\n\n## 1. 某某模型发布\n\n- **链接**：https://x\n{}\n",
            "正文细节。".repeat(400)
        );
        let summary = "今日筛选出 7 条值得关注的条目：1) ……；2) ……";
        let picked = pick_full_report(std::slice::from_ref(&report), summary);
        assert_eq!(picked.as_deref(), Some(report.trim()));
    }

    #[test]
    fn strips_contract_envelope_from_picked_report() {
        let body = format!(
            "# 未交作业\n\n## 已过期\n\n- **作业 A** —— 截止 2026-11-08\n{}",
            "补充说明。".repeat(400)
        );
        let report = format!("{body}\n\n```json\n{{\"summary\":\"压缩摘要\"}}\n```");
        let picked = pick_full_report(&[report], "压缩摘要").unwrap();
        assert_eq!(picked, body);
        assert!(!picked.contains("```json"));
        assert!(!picked.contains("压缩摘要"));
    }

    /// 正文不够长、或不像交付物时，不动 summary。
    #[test]
    fn keeps_summary_when_no_full_report() {
        let summary = "今日筛选出 7 条值得关注的条目：1) ……";
        assert!(pick_full_report(&["短消息".to_owned()], summary).is_none());
        let chatter = "我先查一下接口。".repeat(200);
        assert!(pick_full_report(&[chatter], summary).is_none());
    }

    /// 底座最终 JSON 里的媒体：字符串路径与对象两种写法都要认。
    #[test]
    fn parses_media_from_agent_json() {
        let result = parse_agent_result(
            r#"{"summary":"done","media":["shot.png",{"kind":"image","source":"charts/a.png","filename":"a.png"}]}"#,
        )
        .unwrap();
        assert_eq!(result.summary, "done");
        assert_eq!(result.media.len(), 2);
        assert_eq!(result.media[0].source, "shot.png");
        assert_eq!(result.media[0].kind, MediaKind::Image, "缺 kind 按扩展名猜");
        assert_eq!(result.media[1].source, "charts/a.png");
        assert_eq!(result.media[1].filename.as_deref(), Some("a.png"));
    }

    /// media 形状不对时不能连累 summary——整条判失败等于白跑一次。
    #[test]
    fn tolerates_malformed_media() {
        let result = parse_agent_result(
            r#"{"summary":"done","media":[{"nope":1},42,"",{"source":"ok.png"}]}"#,
        )
        .unwrap();
        assert_eq!(result.summary, "done");
        assert_eq!(result.media.len(), 1);
        assert_eq!(result.media[0].source, "ok.png");
    }

    /// 最后一条不是 JSON 时，整段文本当 summary（既有兜底口径）。
    #[test]
    fn plain_text_becomes_summary() {
        let result = parse_agent_result("  直接一段话  ").unwrap();
        assert_eq!(result.summary, "直接一段话");
    }

    /// 交付物就是模型写的这段文本。JSON 是**内容**，不再是信封——
    /// 报告里引用的 JSON 片段必须原样保留（旧解析会把第一个 `{...}` 挖掉）。
    #[test]
    fn a_json_example_inside_a_report_is_kept() {
        let report = "## 接口示例\n\n返回：\n\n```json\n{\"a\": 1}\n```\n\n以上。";
        let result = parse_agent_result(report).unwrap();
        assert_eq!(result.summary, report);
    }

    /// 正文中间出现带 `summary` 字段的 JSON（接口文档常见）也不是信封。
    #[test]
    fn a_summary_key_inside_a_report_is_not_an_envelope() {
        let report = "## 接口\n\n返回：\n\n```json\n{\"summary\": \"ok\"}\n```\n\n以上。";
        let result = parse_agent_result(report).unwrap();
        assert_eq!(result.summary, report);
    }

    /// 没有 summary 字段的 JSON 围栏也照常交付——那是模型的答案，不是信封。
    #[test]
    fn a_json_block_without_summary_is_delivered_as_content() {
        let raw = "```ru41-screen\n{\"relevant\":[{\"id\":\"2611.09734\",\"title\":\"x\"}]}\n```";
        let result = parse_agent_result(raw).expect("纯文本交付物");
        assert!(result.summary.contains("ru41-screen"), "{}", result.summary);
    }

    /// 「机器消费的指令围栏」（ru41-organize）里装的是给插件执行的指令，
    /// 没有 summary 是契约如此——收下它，别判契约不符让任务重试
    /// （2026-11-22 收件箱整理任务重试 9 次后放弃的根因）。
    #[test]
    fn accepts_instruction_fence_as_deliverable() {
        let raw = "```ru41-organize\n{\"moves\":[{\"from\":\"00-Inbox-收件箱/a.md\",\"to\":\"03-Knowledge-知识/a.md\"}],\"deletes\":[],\"todos\":[],\"events\":[],\"skipped\":[]}\n```";
        let result = parse_agent_result(raw).expect("指令围栏该被收下");
        assert!(
            result.summary.contains("ru41-organize"),
            "{}",
            result.summary
        );
        assert!(result.summary.contains("moves"), "{}", result.summary);
    }

    /// 围栏前面带一句过场话也一样认——只取围栏那段，前面的散文不带进去。
    #[test]
    fn accepts_instruction_fence_with_leading_prose() {
        let raw = "整理如下：\n```ru41-organize\n{\"moves\":[],\"skipped\":[]}\n```";
        let result = parse_agent_result(raw).expect("指令围栏该被收下");
        assert!(
            result.summary.starts_with("```ru41-organize"),
            "{}",
            result.summary
        );
        assert!(!result.summary.contains("整理如下"), "{}", result.summary);
    }

    /// 围栏正文不是 JSON → 不算「指令交付物」，按原有兜底当普通文本处理
    /// （插件侧 extract_plan 会拒掉它，走它自己的重试与放弃路径）。
    #[test]
    fn rejects_instruction_fence_with_non_json_body() {
        let raw = "```ru41-organize\n这不是 JSON\n```";
        assert!(
            !is_instruction_deliverable(raw),
            "正文不是 JSON 时不该被当成指令交付物"
        );
    }

    /// 没登记的围栏只是正文里的一段代码块：整段照常交付，不静默吞掉内容。
    #[test]
    fn unregistered_fence_is_delivered_as_text() {
        let raw = "```ru41-anything\n{\"relevant\":[]}\n```";
        let result = parse_agent_result(raw).expect("纯文本交付物");
        assert_eq!(result.summary, raw);
    }

    /// 名单里的每个围栏都要能被认下来——登记了却认不了，等于白登记。
    #[test]
    fn every_registered_fence_is_accepted() {
        for fence in crate::domain::fence::INSTRUCTION_FENCES {
            let raw = format!("```{fence}\n{{\"moves\":[]}}\n```");
            assert!(
                parse_agent_result(&raw).is_ok(),
                "{fence} 登记在名单里，却没被认成交付物"
            );
        }
    }

    /// 散文 + 契约 JSON（模型把 JSON 附在末尾）：交散文，JSON 是信封不外发。
    #[test]
    fn prose_wins_over_trailing_contract_json() {
        let raw = "Vault is clean and the commit landed.\n\n本次笔记要点\n1. OSI 架构\n2. 身份鉴别\n\n{\"summary\":\"## 2026-11-09 课堂笔记全文\"}\n";
        let result = parse_agent_result(raw).unwrap();
        assert!(
            result.summary.contains("本次笔记要点"),
            "{}",
            result.summary
        );
        assert!(
            !result.summary.contains("\"summary\""),
            "{}",
            result.summary
        );
        assert!(
            !result.summary.contains("课堂笔记全文"),
            "{}",
            result.summary
        );
    }

    /// 模型的过场话 + 契约 JSON（2026-11-12 港澳出行问答实测）：散文只是
    /// 「我已拿到所需信息」这种过场话，真答案在契约 JSON 的 summary 里——
    /// 交过场话等于把答案扔了。
    #[test]
    fn preamble_prose_does_not_hide_contract_summary() {
        let preamble = "I have everything needed. Both answers are grounded in the vault travel note \
             (SoSIM procedure) and official SoSIM pages (real-name registration steps), plus \
             Hong Kong's official plug/voltage standards.";
        let answer = format!(
            "# 三角插头能在港直插吗？\n\n{}",
            "不能直插，必须带英标 Type G 转换头。".repeat(40)
        );
        let raw = format!(
            "{preamble}\n\n{{\"summary\":{}}}",
            serde_json::to_string(&answer).unwrap()
        );
        let result = parse_agent_result(&raw).unwrap();
        assert!(result.summary.contains("三角插头"), "{}", result.summary);
        assert!(
            !result.summary.contains("I have everything needed"),
            "{}",
            result.summary
        );
    }

    /// 散文里带括号、契约 JSON 在后面：仍要认出契约对象，不能被散文里的 { 抢走。
    #[test]
    fn contract_json_survives_braces_in_prose() {
        let raw = "说明：集合 {A, B} 之类的记号。\n\n{\"summary\":\"报告正文\"}\n";
        let result = parse_agent_result(raw).unwrap();
        assert_eq!(result.summary, "报告正文");
    }

    /// 只有契约 JSON：交 summary（日报/论文那类就是这种形态）。
    #[test]
    fn contract_json_only_delivers_summary() {
        let result = parse_agent_result("{\"summary\":\"报告正文\"}").unwrap();
        assert_eq!(result.summary, "报告正文");
    }

    /// 结尾的 JSON 块没有 summary 字段 → 不是信封，整段按正文交付（不挖补）。
    #[test]
    fn trailing_json_block_is_content_not_an_envelope() {
        let raw = "# 论文筛选报告\n\n第一篇很好。\n\n```json\n{\"relevant\":[]}\n```";
        let result = parse_agent_result(raw).unwrap();
        assert_eq!(result.summary, raw);
    }

    /// 带代码围栏的正文 + 契约 JSON：围栏与前置分隔线都只是信封，不能漏给用户。
    #[test]
    fn strips_contract_code_fences_from_prose() {
        let raw = "今天 18:20 下课，最后一节是「五史」教育。\n\n---\n\n```json\n{\"summary\":\"18:20 下课\"}\n```";
        let result = parse_agent_result(raw).unwrap();
        assert_eq!(result.summary, "今天 18:20 下课，最后一节是「五史」教育。");
    }
}
