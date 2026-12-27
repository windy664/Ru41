//! 纯 Rust 的 Office 文本提取：**docx / pptx / xlsx → markdown**。
//!
//! 只做「可读副本」：文字、段落、简单表格；公式、版式、嵌图仍以原件为准。
//! 目标是去掉 `pandoc` / `soffice` / `python3 + openpyxl` 三个外部依赖在
//! 「把附件变成能读的文本」这条路径上的必要性（桌面/移动客户端装不了它们）。
//!
//! 已知取舍：
//! - docx 只识别 `HeadingN` / `Title` 样式与项目符号，不还原编号方案；
//! - pptx 按幻灯片出文本，不还原版式与备注；
//! - xlsx 每张 sheet 一张 markdown 表，最多 200 行（与旧 openpyxl 脚本一致）；
//! - 单个 XML 条目限制 32MB，防压缩炸弹。

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, bail};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, BytesText, Event};
use zip::ZipArchive;

/// 单个 XML 条目的解压上限。
const MAX_ENTRY_BYTES: u64 = 32 * 1024 * 1024;
/// xlsx 每个 sheet 最多渲染的行数（与旧 openpyxl 脚本一致）。
const MAX_SHEET_ROWS: usize = 200;

/// 0.42 的 `Event::Text` 是转义后的原文；统一在这里反转义。
fn unescaped(text: BytesText<'_>) -> String {
    let raw = text.into_inner();
    match quick_xml::escape::unescape(&raw) {
        Ok(value) => value.into_owned(),
        Err(_) => raw.into_owned(),
    }
}

/// 预定义实体以 `Event::GeneralRef` 单独出现（0.42 起与文本分离）。
fn entity_text(name: &str) -> Option<&'static str> {
    match name {
        "amp" => Some("&"),
        "lt" => Some("<"),
        "gt" => Some(">"),
        "quot" => Some("\""),
        "apos" => Some("'"),
        _ => None,
    }
}

/// 按扩展名提取文本，返回 markdown。
pub fn to_markdown(path: &Path) -> Result<String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        "docx" => docx_to_markdown(path),
        "pptx" => pptx_to_markdown(path),
        "xlsx" => xlsx_to_markdown(path),
        other => bail!("不支持的 Office 扩展名：{other}（只支持 docx/pptx/xlsx）"),
    }
}

/// docx → markdown：标题、段落、列表、简单表格。
pub fn docx_to_markdown(path: &Path) -> Result<String> {
    let xml = read_entry(path, "word/document.xml")?
        .context("docx 缺少 word/document.xml（不是有效的 docx）")?;
    Ok(render_docx(&xml))
}

/// pptx → markdown：每页一个 `## Slide N`，页内按段落出文本。
pub fn pptx_to_markdown(path: &Path) -> Result<String> {
    let mut archive = open(path)?;
    let mut slides: Vec<(u32, String)> = Vec::new();
    let names: Vec<String> = archive
        .file_names()
        .filter_map(|name| name.ok())
        .map(|name| name.into_owned())
        .collect();
    for name in names {
        let Some(index) = slide_index(&name) else {
            continue;
        };
        let xml =
            read_entry_from(&mut archive, &name)?.with_context(|| format!("读取 {name} 失败"))?;
        slides.push((index, render_pptx_slide(&xml)));
    }
    if slides.is_empty() {
        bail!("pptx 里没有找到幻灯片（ppt/slides/slideN.xml）");
    }
    slides.sort_by_key(|(index, _)| *index);
    let mut out = String::new();
    for (position, (index, text)) in slides.iter().enumerate() {
        out.push_str(&format!("## Slide {}\n\n", index + 1));
        if text.trim().is_empty() {
            out.push_str("_(空白页)_\n\n");
        } else {
            out.push_str(text.trim());
            out.push_str("\n\n");
        }
        let _ = position;
    }
    Ok(out)
}

/// xlsx → markdown：每张 sheet 一张表（首行作表头）。
pub fn xlsx_to_markdown(path: &Path) -> Result<String> {
    let mut archive = open(path)?;
    let shared = match read_entry_from(&mut archive, "xl/sharedStrings.xml")? {
        Some(xml) => parse_shared_strings(&xml),
        None => Vec::new(),
    };
    let sheet_names = match read_entry_from(&mut archive, "xl/workbook.xml")? {
        Some(xml) => parse_sheet_names(&xml),
        None => Vec::new(),
    };
    let mut sheets: Vec<(u32, String)> = Vec::new();
    let names: Vec<String> = archive
        .file_names()
        .filter_map(|name| name.ok())
        .map(|name| name.into_owned())
        .collect();
    for name in names {
        let Some(index) = sheet_index(&name) else {
            continue;
        };
        let Some(xml) = read_entry_from(&mut archive, &name)? else {
            continue;
        };
        let rows = parse_sheet(&xml, &shared);
        if rows.is_empty() {
            continue;
        }
        let title = sheet_names
            .get(index as usize)
            .cloned()
            .unwrap_or_else(|| format!("Sheet{}", index + 1));
        sheets.push((index, render_table(&title, &rows)));
    }
    if sheets.is_empty() {
        bail!("xlsx 里没有找到可读的 sheet 数据");
    }
    sheets.sort_by_key(|(index, _)| *index);
    Ok(sheets
        .into_iter()
        .map(|(_, text)| text)
        .collect::<Vec<_>>()
        .join("\n"))
}

// ---------------------------------------------------------------- docx

#[derive(Default)]
struct DocxState {
    out: String,
    paragraph: String,
    style: Option<String>,
    in_text: bool,
    in_paragraph: bool,
    list_item: bool,
    table: Option<Vec<Vec<String>>>,
    row: Vec<String>,
    cell: String,
}

fn render_docx(xml: &str) -> String {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut state = DocxState::default();

    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) | Ok(Event::Empty(event)) => {
                let name = event.name().into_inner().to_owned();
                match name.as_str() {
                    "w:p" => {
                        state.in_paragraph = true;
                        state.paragraph.clear();
                        state.style = None;
                        state.list_item = false;
                    }
                    "w:pStyle" => {
                        if let Some(value) = attr_value(&event, "w:val") {
                            state.style = Some(value);
                        }
                    }
                    "w:numPr" => state.list_item = true,
                    "w:t" => state.in_text = true,
                    "w:tab" => state.paragraph.push('\t'),
                    "w:br" => state.paragraph.push('\n'),
                    "w:tbl" => state.table = Some(Vec::new()),
                    "w:tr" => state.row.clear(),
                    "w:tc" => state.cell.clear(),
                    _ => {}
                }
            }
            Ok(Event::Text(text)) => {
                if state.in_text {
                    let value = unescaped(text);
                    if state.table.is_some() {
                        state.cell.push_str(&value);
                    } else {
                        state.paragraph.push_str(&value);
                    }
                }
            }
            Ok(Event::GeneralRef(reference)) => {
                if state.in_text
                    && let Some(text) = entity_text(&reference.into_inner())
                {
                    if state.table.is_some() {
                        state.cell.push_str(text);
                    } else {
                        state.paragraph.push_str(text);
                    }
                }
            }
            Ok(Event::End(event)) => {
                let name = event.name().into_inner().to_owned();
                match name.as_str() {
                    "w:t" => state.in_text = false,
                    "w:p" => {
                        state.in_paragraph = false;
                        let text = state.paragraph.trim().to_owned();
                        if state.table.is_some() {
                            if !state.cell.is_empty() {
                                state.cell.push('\n');
                            }
                            state.cell.push_str(&text);
                        } else if !text.is_empty() {
                            flush_paragraph(
                                &mut state.out,
                                &text,
                                state.style.as_deref(),
                                state.list_item,
                            );
                        }
                    }
                    "w:tc" => {
                        let cell = state.cell.trim().replace('\n', " ");
                        state.row.push(cell);
                        state.cell.clear();
                    }
                    "w:tr" => {
                        if !state.row.is_empty()
                            && let Some(table) = state.table.as_mut()
                        {
                            table.push(std::mem::take(&mut state.row));
                        }
                    }
                    "w:tbl" => {
                        if let Some(table) = state.table.take()
                            && !table.is_empty()
                        {
                            render_table_into(&mut state.out, &table);
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(error) => {
                eprintln!("[ooxml] docx XML 解析中断：{error}");
                break;
            }
            _ => {}
        }
    }
    state.out.trim_end().to_owned()
}

fn flush_paragraph(out: &mut String, text: &str, style: Option<&str>, list_item: bool) {
    let level = style
        .and_then(|style| style.strip_prefix("Heading"))
        .and_then(|n| n.parse::<usize>().ok())
        .filter(|n| (1..=6).contains(n));
    match (level, style) {
        (Some(level), _) => {
            out.push_str(&format!("{} {}\n\n", "#".repeat(level), text));
        }
        (None, Some("Title")) => out.push_str(&format!("# {text}\n\n")),
        _ if list_item => out.push_str(&format!("- {text}\n")),
        _ => out.push_str(&format!("{text}\n\n")),
    }
}

// ---------------------------------------------------------------- pptx

fn render_pptx_slide(xml: &str) -> String {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut paragraphs: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_text = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) | Ok(Event::Empty(event)) => match event.name().into_inner() {
                "a:t" => in_text = true,
                "a:br" => current.push('\n'),
                _ => {}
            },
            Ok(Event::Text(text)) => {
                if in_text {
                    current.push_str(&unescaped(text));
                }
            }
            Ok(Event::End(event)) => match event.name().into_inner() {
                "a:t" => in_text = false,
                "a:p" => {
                    let text = current.trim().to_owned();
                    if !text.is_empty() {
                        paragraphs.push(text);
                    }
                    current.clear();
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(error) => {
                eprintln!("[ooxml] pptx XML 解析中断：{error}");
                break;
            }
            _ => {}
        }
    }
    paragraphs.join("\n\n")
}

fn slide_index(name: &str) -> Option<u32> {
    let rest = name
        .strip_prefix("ppt/slides/slide")?
        .strip_suffix(".xml")?;
    rest.parse().ok().map(|n: u32| n.saturating_sub(1))
}

// ---------------------------------------------------------------- xlsx

fn parse_shared_strings(xml: &str) -> Vec<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_item = false;
    let mut in_text = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) | Ok(Event::Empty(event)) => match event.name().into_inner() {
                "si" => {
                    in_item = true;
                    current.clear();
                }
                "t" => in_text = true,
                _ => {}
            },
            Ok(Event::Text(text)) => {
                if in_text {
                    current.push_str(&unescaped(text));
                }
            }
            Ok(Event::End(event)) => match event.name().into_inner() {
                "t" => in_text = false,
                "si" => {
                    in_item = false;
                    out.push(std::mem::take(&mut current));
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    let _ = in_item;
    out
}

fn parse_sheet_names(xml: &str) -> Vec<String> {
    let mut reader = Reader::from_str(xml);
    let mut out = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) | Ok(Event::Empty(event)) => {
                if event.name().into_inner() == "sheet"
                    && let Some(name) = attr_value(&event, "name")
                {
                    out.push(name);
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    out
}

fn parse_sheet(xml: &str, shared: &[String]) -> Vec<Vec<String>> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut rows: BTreeMap<u32, BTreeMap<u32, String>> = BTreeMap::new();
    let mut row_index: u32 = 0;
    let mut column: u32 = 0;
    let mut cell_type: Option<String> = None;
    let mut in_value = false;
    let mut in_inline_text = false;
    let mut value = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) | Ok(Event::Empty(event)) => match event.name().into_inner() {
                "row" => {
                    row_index = attr_value(&event, "r")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(row_index + 1);
                }
                "c" => {
                    column = attr_value(&event, "r")
                        .as_deref()
                        .and_then(column_index)
                        .unwrap_or(column + 1);
                    cell_type = attr_value(&event, "t");
                    value.clear();
                }
                "v" => in_value = true,
                "t" => in_inline_text = true,
                _ => {}
            },
            Ok(Event::Text(text)) => {
                if in_value || in_inline_text {
                    value.push_str(&unescaped(text));
                }
            }
            Ok(Event::End(event)) => match event.name().into_inner() {
                "v" => in_value = false,
                "t" => in_inline_text = false,
                "c" => {
                    let text = match cell_type.as_deref() {
                        Some("s") => value
                            .parse::<usize>()
                            .ok()
                            .and_then(|index| shared.get(index).cloned())
                            .unwrap_or_default(),
                        Some("inlineStr") => std::mem::take(&mut value),
                        _ => std::mem::take(&mut value),
                    };
                    let text = text.trim().to_owned();
                    if !text.is_empty() {
                        rows.entry(row_index).or_default().insert(column, text);
                    }
                }
                "row" => {}
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }

    let mut out: Vec<Vec<String>> = Vec::new();
    for (_, row) in rows {
        let max = row.keys().copied().max().unwrap_or(0) as usize;
        let mut line = vec![String::new(); max + 1];
        for (col, value) in row {
            if let Some(slot) = line.get_mut(col as usize) {
                *slot = value;
            }
        }
        out.push(line);
        if out.len() >= MAX_SHEET_ROWS {
            break;
        }
    }
    out
}

/// "AB12" → 列号（0-based）：A→0, Z→25, AA→26。
fn column_index(reference: &str) -> Option<u32> {
    let letters: String = reference
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    if letters.is_empty() {
        return None;
    }
    let mut index: u32 = 0;
    for c in letters.chars() {
        index = index * 26 + (c.to_ascii_uppercase() as u32 - 'A' as u32 + 1);
    }
    Some(index - 1)
}

fn sheet_index(name: &str) -> Option<u32> {
    let rest = name
        .strip_prefix("xl/worksheets/sheet")?
        .strip_suffix(".xml")?;
    rest.parse().ok().map(|n: u32| n.saturating_sub(1))
}

fn render_table(title: &str, rows: &[Vec<String>]) -> String {
    let mut out = String::new();
    out.push_str(&format!("## {title}\n\n"));
    render_table_into(&mut out, rows);
    out
}

fn render_table_into(out: &mut String, rows: &[Vec<String>]) {
    let columns = rows.iter().map(|row| row.len()).max().unwrap_or(0);
    if columns == 0 {
        return;
    }
    let escape = |cell: &str| cell.replace('|', "\\|").replace('\n', " ");
    let header = &rows[0];
    let mut line: Vec<String> = Vec::with_capacity(columns);
    for index in 0..columns {
        line.push(escape(header.get(index).map(String::as_str).unwrap_or("")));
    }
    out.push_str(&format!("| {} |\n", line.join(" | ")));
    out.push_str(&format!("|{} \n", " --- |".repeat(columns)));
    for row in rows.iter().skip(1) {
        let mut line: Vec<String> = Vec::with_capacity(columns);
        for index in 0..columns {
            line.push(escape(row.get(index).map(String::as_str).unwrap_or("")));
        }
        out.push_str(&format!("| {} |\n", line.join(" | ")));
    }
    out.push('\n');
}

// ---------------------------------------------------------------- zip helpers

fn open(path: &Path) -> Result<ZipArchive<std::fs::File>> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("打开 Office 文件失败：{}", path.display()))?;
    ZipArchive::new(file).with_context(|| format!("{} 不是有效的 ZIP/OOXML 包", path.display()))
}

fn read_entry(path: &Path, name: &str) -> Result<Option<String>> {
    let mut archive = open(path)?;
    read_entry_from(&mut archive, name)
}

fn read_entry_from<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    name: &str,
) -> Result<Option<String>> {
    let mut file = match archive.by_name(name) {
        Ok(file) => file,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("读取 {name} 失败")),
    };
    if file.size() > MAX_ENTRY_BYTES {
        bail!("{name} 解压后超过 {MAX_ENTRY_BYTES} 字节，拒绝处理");
    }
    let mut bytes = Vec::new();
    file.by_ref()
        .take(MAX_ENTRY_BYTES)
        .read_to_end(&mut bytes)?;
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

fn attr_value(event: &BytesStart<'_>, key: &str) -> Option<String> {
    for attribute in event.attributes().flatten() {
        if attribute.key.as_ref() == key {
            return Some(
                quick_xml::escape::unescape(&attribute.value)
                    .map(|value| value.into_owned())
                    .unwrap_or_else(|_| attribute.value.into_owned()),
            );
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    fn build_zip(path: &Path, entries: &[(&str, &str)]) {
        let file = std::fs::File::create(path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        for (name, content) in entries {
            writer
                .start_file(*name, SimpleFileOptions::default())
                .unwrap();
            writer.write_all(content.as_bytes()).unwrap();
        }
        writer.finish().unwrap();
    }

    #[test]
    fn docx_extracts_headings_paragraphs_lists_and_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.docx");
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>
<w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>课程总结</w:t></w:r></w:p>
<w:p><w:r><w:t>第一段</w:t></w:r><w:r><w:t>第二句</w:t></w:r></w:p>
<w:p><w:pPr><w:numPr/></w:pPr><w:r><w:t>要点一</w:t></w:r></w:p>
<w:tbl>
  <w:tr><w:tc><w:p><w:r><w:t>姓名</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>分数</w:t></w:r></w:p></w:tc></w:tr>
  <w:tr><w:tc><w:p><w:r><w:t>张三</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>90</w:t></w:r></w:p></w:tc></w:tr>
</w:tbl>
</w:body></w:document>"#;
        build_zip(&path, &[("word/document.xml", xml)]);

        let markdown = docx_to_markdown(&path).unwrap();
        assert!(markdown.contains("# 课程总结"), "标题层级丢了：{markdown}");
        assert!(
            markdown.contains("第一段第二句"),
            "同一段落的多段 run 要拼接"
        );
        assert!(markdown.contains("- 要点一"), "列表项丢了");
        assert!(markdown.contains("| 姓名 | 分数 |"), "表头丢了：{markdown}");
        assert!(markdown.contains("| 张三 | 90 |"), "表格行丢了：{markdown}");
    }

    #[test]
    fn pptx_extracts_slides_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deck.pptx");
        let slide = |text: &str| {
            format!(
                r#"<?xml version="1.0"?><p:sld xmlns:a="a"><p:cSld><p:spTree><p:sp><p:txBody>
<a:p><a:r><a:t>{text}</a:t></a:r></a:p>
<a:p><a:r><a:t>第二行</a:t></a:r></a:p>
</p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#
            )
        };
        build_zip(
            &path,
            &[
                ("ppt/slides/slide1.xml", &slide("开场")),
                ("ppt/slides/slide2.xml", &slide("结论")),
            ],
        );

        let markdown = pptx_to_markdown(&path).unwrap();
        let first = markdown.find("## Slide 1").unwrap();
        let second = markdown.find("## Slide 2").unwrap();
        assert!(first < second, "幻灯片顺序不对：{markdown}");
        assert!(markdown.contains("开场") && markdown.contains("结论"));
        assert!(markdown.contains("第二行"));
    }

    #[test]
    fn xlsx_reads_shared_strings_and_builds_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("book.xlsx");
        let shared = r#"<?xml version="1.0"?><sst xmlns="x">
<si><t>姓名</t></si><si><t>分数</t></si><si><t>张三</t></si></sst>"#;
        let sheet = r#"<?xml version="1.0"?><worksheet xmlns="x"><sheetData>
<row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c></row>
<row r="2"><c r="A2" t="s"><v>2</v></c><c r="B2"><v>95</v></c></row>
</sheetData></worksheet>"#;
        let workbook = r#"<?xml version="1.0"?><workbook xmlns="x"><sheets>
<sheet name="成绩" sheetId="1" r:id="rId1"/></sheets></workbook>"#;
        build_zip(
            &path,
            &[
                ("xl/sharedStrings.xml", shared),
                ("xl/worksheets/sheet1.xml", sheet),
                ("xl/workbook.xml", workbook),
            ],
        );

        let markdown = xlsx_to_markdown(&path).unwrap();
        assert!(markdown.contains("## 成绩"), "sheet 名丢了：{markdown}");
        assert!(markdown.contains("| 姓名 | 分数 |"), "表头丢了：{markdown}");
        assert!(markdown.contains("| 张三 | 95 |"), "数据行丢了：{markdown}");
    }

    #[test]
    fn column_reference_math() {
        assert_eq!(column_index("A1"), Some(0));
        assert_eq!(column_index("Z9"), Some(25));
        assert_eq!(column_index("AA1"), Some(26));
        assert_eq!(column_index("12"), None);
    }

    #[test]
    fn non_zip_input_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.docx");
        std::fs::write(&path, b"not a zip").unwrap();
        assert!(docx_to_markdown(&path).is_err());
    }

    #[test]
    fn missing_part_is_a_clear_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.docx");
        build_zip(&path, &[("other.txt", "x")]);
        let error = docx_to_markdown(&path).unwrap_err().to_string();
        assert!(
            error.contains("word/document.xml"),
            "错误信息要能定位：{error}"
        );
    }
}
