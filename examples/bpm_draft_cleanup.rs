use ru41::adapters::ehall::{EhallClient, EhallConfig};
use ru41::bootstrap::config::Config;
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (config, _) = Config::load(Some(std::path::Path::new(
        "/home/torin/Projects/Ru41/ru41.toml",
    )))?;
    let client = EhallClient::new(EhallConfig::from_config(&config)?);
    client.ensure().await?;
    let fields = vec![
        ("WF_Action".to_owned(), "del".to_owned()),
        (
            "WF_OrUnid".to_owned(),
            "ec2a2ea6093fb04c350bf290a53dec914546".to_owned(),
        ),
        ("wf_num".to_owned(), "V_S005_G008".to_owned()),
    ];
    let body = client.bpm_post_form("view", &fields).await?;
    println!("{body}");
    Ok(())
}
