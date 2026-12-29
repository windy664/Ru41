//! 二维码图片解码（当前用于智慧树扫码登录）。
//!
//! 平台只返回 base64 PNG，二维码里的登录短链要自己解出来；这里复用根 crate
//! 已有的 `image` + `rqrr` 依赖，避免每个插件各自带一套二维码实现。
use anyhow::{Context, Result};

/// 解码 PNG 图片里所有二维码文本（通常只有一个）。
pub fn decode_png_texts(bytes: &[u8]) -> Result<Vec<String>> {
    let image = image::load_from_memory(bytes)
        .context("二维码图片无法解码为位图")?
        .into_luma8();
    let mut prepared = rqrr::PreparedImage::prepare(image);
    let grids = prepared.detect_grids();
    let mut texts = Vec::new();
    for grid in grids {
        let (_, text) = grid.decode().context("二维码内容解码失败")?;
        texts.push(text);
    }
    Ok(texts)
}
