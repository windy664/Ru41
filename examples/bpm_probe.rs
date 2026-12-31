use ru41::adapters::ehall::{EhallClient, EhallConfig};
use ru41::bootstrap::config::Config;
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args().nth(1).unwrap_or_else(|| "/bpm/".into());
    let out = std::env::args()
        .nth(2)
        .unwrap_or_else(|| "/tmp/bpm_probe.out".into());
    let (config, _) = Config::load(Some(std::path::Path::new(
        "/home/torin/Projects/Ru41/ru41.toml",
    )))?;
    let client = EhallClient::new(EhallConfig::from_config(&config)?);
    client.ensure().await?;
    let body = client.get_authed_text(&path).await?;
    std::fs::write(&out, &body)?;
    println!("{} bytes -> {}", body.len(), out);
    Ok(())
}
