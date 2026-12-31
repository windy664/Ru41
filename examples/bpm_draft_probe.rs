//! 一次性探针：在 BPM 表单上「暂存」一份草稿（不发流程），验证
//! WF_SelCopyUser / WF_CopyUserList 等字段是否被引擎接受。
//! 运行后请从草稿箱删除。
use regex::Regex;
use ru41::adapters::ehall::{EhallClient, EhallConfig};
use ru41::bootstrap::config::Config;

const FORM_URL: &str =
    "/bpm/rule?wf_num=R_S003_B036&wf_processid=036640790b5630408f08cec03c3da7a204f1";

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (config, _) = Config::load(Some(std::path::Path::new(
        "/home/torin/Projects/Ru41/ru41.toml",
    )))?;
    let client = EhallClient::new(EhallConfig::from_config(&config)?);
    client.ensure().await?;
    let html = client.get_authed_text(FORM_URL).await?;
    let doc_unid = attr_value(&html, "WF_DocUnid").expect("docunid");
    eprintln!("form docunid = {doc_unid}");

    let mut fields = Vec::new();
    // 所有 input（含 hidden）的 name/value
    let input_re = Regex::new(r#"(?is)<input\b([^>]*)>"#)?;
    let name_re = Regex::new(r#"(?i)\bname\s*=\s*["']([^"']*)["']"#)?;
    let value_re = Regex::new(r#"(?i)\bvalue\s*=\s*["']([^"']*)["']"#)?;
    for cap in input_re.captures_iter(&html) {
        let attrs = &cap[1];
        let name = name_re.captures(attrs).map(|c| c[1].to_owned());
        let Some(name) = name else { continue };
        if name.is_empty() || name == "WF_NextNodeSelect" || name == "WF_T10003" {
            continue;
        }
        let value = value_re
            .captures(attrs)
            .map(|c| c[1].to_owned())
            .unwrap_or_default();
        // 跳过按钮类
        if attrs.to_ascii_lowercase().contains("type=\"submit\"")
            || attrs.to_ascii_lowercase().contains("type='submit'")
        {
            continue;
        }
        fields.push((name, value));
    }
    // 可见必填项
    fields.push(("text6".into(), "123456".into()));
    fields.push(("gouxuan".into(), "zhifumima".into()));
    // 传阅给自己：页面按 WF_CopyUserList 提交（encodeURIComponent 后的值）
    fields.push(("WF_SelCopyUser".into(), "2640243101".into()));
    fields.push(("WF_CopyUserList".into(), "2640243101".into()));
    // 不选下一环节，避免草稿里带错路由；暂存接口不看这些
    eprintln!("posting {} fields to R_S003_B031", fields.len());
    let body = client
        .bpm_post_form("r?wf_num=R_S003_B031", &fields)
        .await?;
    println!("{}", body.chars().take(800).collect::<String>());
    Ok(())
}

fn attr_value(html: &str, name: &str) -> Option<String> {
    let re = Regex::new(&format!(
        r#"(?is)<input\b[^>]*\bname\s*=\s*["']{name}["'][^>]*\bvalue\s*=\s*["']([^"']*)["']"#
    ))
    .ok()?;
    re.captures(html).map(|c| c[1].to_owned())
}
