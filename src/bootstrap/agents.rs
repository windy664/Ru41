//! 根据启动配置装配底座；入口层无需了解协议或具体构造细节。
use crate::{
    adapters::agent::codex::{CodexAgent, SandboxMode},
    bootstrap::config::GatewaySection,
    ports::agent::BackendRegistry,
};
use anyhow::Result;
use std::{path::PathBuf, sync::Arc};

fn codex_agent(
    bin: PathBuf,
    model: Option<String>,
    provider: Option<&crate::bootstrap::config::CodexProviderSection>,
    extra_overrides: &[String],
    output_schema: bool,
    sandbox: SandboxMode,
) -> Result<CodexAgent> {
    // 在切换子进程工作目录前，先解析显式的相对可执行路径。
    let executable = if bin.components().count() > 1 {
        std::fs::canonicalize(bin)?
    } else {
        bin.clone()
    };
    let mut config_overrides = match provider {
        Some(section) => crate::adapters::agent::codex::provider::overrides(section)?,
        None => Vec::new(),
    };
    config_overrides.extend(extra_overrides.iter().cloned());
    Ok(CodexAgent {
        executable,
        model,
        config_overrides,
        output_schema,
        sandbox,
    })
}

/// CLI 覆盖项；现有 --model 和 --codex-bin 仍只影响 Codex。
///
/// `app_store` / `todo_options` 给 goose 的只读 App 数据工具用
/// （`app_todos` / `app_calendar`）；None 时不暴露这两个工具。
#[derive(Default, Clone)]
pub struct AgentOverrides {
    pub codex_bin: Option<PathBuf>,
    pub codex_model: Option<String>,
    pub app_store: Option<Arc<dyn crate::ports::storage::TaskStore>>,
    pub todo_options: Option<crate::domain::todo::TodoOptions>,
}

/// 装配所有已配置底座；不启动进程，也不调用模型。
/// 配置里的额外供应方 → 适配器结构。
fn pi_providers(
    pi: &super::config::PiSection,
) -> std::collections::BTreeMap<String, crate::adapters::agent::pi::PiProvider> {
    pi.providers
        .iter()
        .map(|(name, spec)| {
            (
                name.clone(),
                crate::adapters::agent::pi::PiProvider {
                    base_url: spec.base_url.clone(),
                    api: spec.api.clone(),
                    api_key_env: spec.api_key_env.clone(),
                    api_key_value: None,
                    input: spec.input.clone(),
                },
            )
        })
        .collect()
}

/// 不接网关的装配入口（CLI/旧调用方）。
pub fn registry(
    agents: &super::config::AgentSection,
    overrides: AgentOverrides,
) -> Result<BackendRegistry> {
    registry_with_gateway(agents, None, &[], overrides)
}

/// 装配底座；`gateway` 传入**已启用且已启动**的网关配置时，自动把它注册成
/// Pi 供应方（供应方 + `/v1/models` 的完整模型清单），不再要求手写
/// `[agent.pi.providers.polymas]`。是否改主模型/fallback 由 `[gateway].pi_*` 决定。
pub fn registry_with_gateway(
    agents: &super::config::AgentSection,
    gateway: Option<&GatewaySection>,
    gateway_models: &[String],
    overrides: AgentOverrides,
) -> Result<BackendRegistry> {
    #[cfg(feature = "goose")]
    let app_store = overrides.app_store.clone();
    #[cfg(feature = "goose")]
    let todo_options = overrides.todo_options;
    let codex = codex_agent(
        overrides
            .codex_bin
            .or_else(|| agents.codex.bin.clone())
            .unwrap_or_else(|| "codex".into()),
        overrides.codex_model.or_else(|| agents.codex.model.clone()),
        agents.codex.provider.as_ref(),
        &agents.codex.config_overrides,
        agents.codex.output_schema.unwrap_or(true),
        SandboxMode::parse(agents.codex.sandbox.as_deref())?,
    )?;
    let pi = &agents.pi;
    let mut backends = BackendRegistry::default();
    let skill_roots = if agents.skills.roots.is_empty() {
        crate::skills::default_roots()
    } else {
        agents.skills.roots.clone()
    };
    backends.skills = crate::skills::load_roots(&skill_roots)?;
    // 原生 agent（单轮 BYOK）：仅在环境变量齐备时注册，不影响默认底座清单。
    if let Some(native) = crate::adapters::agent::native::NativeAgent::from_env() {
        backends.register(native)?;
    }
    backends.register(CodexAgent {
        executable: codex.executable.clone(),
        model: codex.model.clone(),
        config_overrides: codex.config_overrides.clone(),
        output_schema: codex.output_schema,
        sandbox: codex.sandbox,
    })?;
    backends.register(crate::adapters::agent::codex::CodexSession {
        executable: codex.executable.clone(),
        model: codex.model.clone(),
        config_overrides: codex.config_overrides.clone(),
        output_schema: codex.output_schema,
        sandbox: codex.sandbox,
    })?;
    if pi.enabled {
        anyhow::ensure!(
            pi.provider.is_none() || pi.model.is_some(),
            "agent.pi.provider requires model"
        );
        // 思考档位与输出上限在装配阶段就校验：Pi 自己不校验 thinking
        // （写错只 warning 然后照默认值跑），配置笔误要在启动时就红，
        // 不能等到任务跑起来才发现「设了等于没设」。
        let thinking = crate::adapters::agent::pi::validate_thinking(pi.thinking.as_deref())?;
        if let Some(max_tokens) = pi.max_tokens {
            anyhow::ensure!(
                max_tokens > 0,
                "agent.pi.max_tokens must be greater than 0 (got {max_tokens})"
            );
        }
        let bin = pi.bin.clone().unwrap_or_else(|| PathBuf::from("pi"));
        let executable = if bin.components().count() > 1 {
            std::fs::canonicalize(bin)?
        } else {
            bin
        };
        let mut model = pi.model.clone();
        let mut provider = pi.provider.clone();
        let mut providers = pi_providers(pi);
        let mut fallback_models = pi.fallback_models.clone();
        let mut extra_models = Vec::new();
        if let Some(gateway) = gateway.filter(|gateway| gateway.pi_enabled()) {
            let provider_id = gateway.pi_provider_or_default();
            let selected_model = gateway
                .pi_model
                .clone()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| polymas::openai::DEFAULT_MODEL_ID.to_owned());
            let selected_label = format!("{provider_id}/{selected_model}");
            let (api_key_env, api_key_value) = {
                let name = gateway.api_key_env_or_default();
                let has_key = std::env::var(&name)
                    .ok()
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
                    .is_some();
                if has_key {
                    (Some(name), None)
                } else {
                    // Pi 强制要求 provider 有 apiKey；网关未设 key 时鉴权关闭，
                    // 任意非空占位值都能过。这里不写真实密钥。
                    (None, Some("ru41-local-gateway".to_owned()))
                }
            };
            providers.entry(provider_id.clone()).or_insert_with(|| {
                crate::adapters::agent::pi::PiProvider {
                    base_url: Some(gateway.pi_base_url_or_default()),
                    api: Some("openai-completions".to_owned()),
                    api_key_env,
                    api_key_value,
                    input: pi.input.clone(),
                }
            });
            // `/v1/models` 的完整清单都挂进 Pi 目录；空清单才回退到默认模型。
            let mut available = gateway_models.to_vec();
            if available.is_empty() || !available.iter().any(|id| id == &selected_model) {
                available.push(selected_model.clone());
            }
            for id in &available {
                let label = format!("{provider_id}/{id}");
                if !extra_models.contains(&label) {
                    extra_models.push(label);
                }
            }
            let primary_unset = provider
                .as_deref()
                .is_none_or(|value| value.trim().is_empty())
                && model.as_deref().is_none_or(|value| value.trim().is_empty());
            // 默认只在 [agent.pi] 完全没配模型时自动当主模型；显式配置的主模型
            // 一律不覆盖。想强制/追加分别用 pi_primary / pi_fallback。
            let auto_primary = gateway.pi_primary.is_none() && primary_unset;
            if gateway.pi_primary == Some(true) || auto_primary {
                provider = Some(provider_id.clone());
                model = Some(selected_model.clone());
            } else if gateway.pi_fallback.unwrap_or(false) {
                let already_primary = provider.as_deref() == Some(provider_id.as_str())
                    && model.as_deref() == Some(selected_model.as_str());
                if !already_primary && !fallback_models.iter().any(|item| item == &selected_label) {
                    fallback_models.push(selected_label);
                }
            }
        }
        let base = crate::adapters::agent::pi::PiAgent {
            executable,
            model: model.clone(),
            provider: provider.clone(),
            base_url: pi.base_url.clone(),
            api: pi.api.clone(),
            api_key_env: pi.api_key_env.clone(),
            session: false,
            session_dir: pi.session_dir.clone(),
            tools: pi.tools.clone(),
            extensions: pi.extensions.clone(),
            extra_env: pi.extra_env.clone(),
            fallback_models: fallback_models.clone(),
            providers: providers.clone(),
            extra_models: extra_models.clone(),
            input: pi.input.clone(),
            max_tokens: pi.max_tokens,
            reasoning: pi.reasoning,
            thinking: thinking.clone(),
            id: "pi".into(),
        };
        backends.register(base)?;
        // 会话底座单独注册：持久化会话并支持按 session_id 恢复。
        if pi.session.unwrap_or(false) {
            backends.register(crate::adapters::agent::pi::PiAgent {
                id: "pi-session".into(),
                session: true,
                ..crate::adapters::agent::pi::PiAgent {
                    executable: pi.bin.clone().unwrap_or_else(|| PathBuf::from("pi")),
                    model,
                    provider,
                    base_url: pi.base_url.clone(),
                    api: pi.api.clone(),
                    api_key_env: pi.api_key_env.clone(),
                    session: false,
                    session_dir: pi.session_dir.clone(),
                    tools: pi.tools.clone(),
                    extensions: pi.extensions.clone(),
                    extra_env: pi.extra_env.clone(),
                    fallback_models,
                    providers,
                    extra_models,
                    input: pi.input.clone(),
                    max_tokens: pi.max_tokens,
                    reasoning: pi.reasoning,
                    thinking: thinking.clone(),
                    id: "pi".into(),
                }
            })?;
        }
    }
    // goose 为默认底座：供应方沿用 [agent.pi] 的端点配置。
    // 网关启用时把 `/v1/models` 也挂到 goose（供应方 + 可选模型清单）；
    // 显式 `[agent.pi]` 主模型不覆盖，网关模型通过任务 `model` 选择。
    #[cfg(feature = "goose")]
    {
        let mut goose =
            crate::adapters::agent::goose::GooseAgent::from_pi(pi).with_tool_policy_from_env();
        if let (Some(store), Some(options)) = (app_store, todo_options) {
            goose = goose.with_app_data(store, options);
        }
        if let Some(gateway) = gateway.filter(|gateway| gateway.pi_enabled()) {
            let provider_id = gateway.pi_provider_or_default();
            let default_model = gateway
                .pi_model
                .clone()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| polymas::openai::DEFAULT_MODEL_ID.to_owned());
            let (api_key_env, api_key_value) = {
                let name = gateway.api_key_env_or_default();
                let has_key = std::env::var(&name)
                    .ok()
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty())
                    .is_some();
                if has_key {
                    (Some(name), None)
                } else {
                    (None, Some("ru41-local-gateway".to_owned()))
                }
            };
            goose = goose.with_gateway(
                &provider_id,
                crate::adapters::agent::goose::GooseProviderOptions {
                    api: Some("openai-completions".to_owned()),
                    base_url: Some(gateway.pi_base_url_or_default()),
                    api_key_env,
                    api_key_value,
                },
                gateway_models,
                &default_model,
            );
        }
        backends.register(goose)?;
    }
    Ok(backends)
}

/// 聊天入口用的底座 id。
///
/// 配置写 `pi` 且开了会话持久化（`[agent.pi] session = true`）时改用
/// `pi-session`——同一底座的「带会话」变体，让同一会话的多轮消息能续接上下文
/// （走 pi 原生 `--session` 恢复，不是宿主侧拼历史）。
/// 后台任务继续用无会话的 `pi`，免得每次轮询都落一个会话文件。
pub fn chat_backend(agents: &super::config::AgentSection, requested: Option<String>) -> String {
    let backend = requested.unwrap_or_else(|| agents.default_backend().to_owned());
    if backend == "pi" && agents.pi.session.unwrap_or(false) {
        "pi-session".into()
    } else {
        backend
    }
}

#[cfg(test)]
mod tests {
    use super::{chat_backend, registry_with_gateway};
    use crate::bootstrap::agents::AgentOverrides;
    use crate::bootstrap::config::{AgentSection, GatewaySection};

    #[test]
    fn chat_uses_session_variant_only_when_session_is_enabled() {
        let mut agents = AgentSection::default();
        assert_eq!(chat_backend(&agents, None), "goose");
        agents.default_backend = Some("pi".into());
        assert_eq!(chat_backend(&agents, None), "pi");
        agents.pi.session = Some(true);
        assert_eq!(chat_backend(&agents, None), "pi-session");
        assert_eq!(chat_backend(&agents, Some("codex".into())), "codex");
        assert_eq!(
            chat_backend(&agents, Some("pi-session".into())),
            "pi-session"
        );
    }

    #[cfg(feature = "goose")]
    #[test]
    fn goose_is_registered_and_is_the_default_backend() {
        let agents = AgentSection::default();
        assert_eq!(agents.default_backend(), "goose");
        let registry = super::registry(&agents, AgentOverrides::default()).unwrap();
        assert!(registry.get("goose").is_ok());
    }

    fn pi_agents() -> AgentSection {
        let mut agents = AgentSection::default();
        agents.pi.enabled = true;
        agents
    }

    fn enabled_gateway() -> GatewaySection {
        GatewaySection {
            enable: Some(true),
            listen: Some("127.0.0.1:18402".into()),
            ..Default::default()
        }
    }

    #[test]
    fn gateway_auto_registers_pi_model_when_nothing_is_configured() {
        let agents = pi_agents();
        let gateway = enabled_gateway();
        let registry =
            registry_with_gateway(&agents, Some(&gateway), &[], AgentOverrides::default()).unwrap();
        let descriptor = registry.get("pi").unwrap().descriptor();
        assert_eq!(descriptor.model.as_deref(), Some("polymas"));
        assert!(descriptor.models.iter().any(|m| m == "polymas/polymas"));
    }

    #[test]
    fn gateway_registers_every_model_from_v1_models() {
        let agents = pi_agents();
        let gateway = enabled_gateway();
        let models = vec![
            "polymas".to_owned(),
            "deepseek-v4.1-flash".to_owned(),
            "kg-kimi".to_owned(),
        ];
        let registry =
            registry_with_gateway(&agents, Some(&gateway), &models, AgentOverrides::default())
                .unwrap();
        let descriptor = registry.get("pi").unwrap().descriptor();
        for model in &models {
            assert!(
                descriptor
                    .models
                    .iter()
                    .any(|item| item == &format!("polymas/{model}")),
                "missing polymas/{model}: {:?}",
                descriptor.models
            );
        }
    }

    #[test]
    fn gateway_does_not_override_explicit_primary_but_stays_selectable() {
        let mut agents = pi_agents();
        agents.pi.provider = Some("intern".into());
        agents.pi.model = Some("Sage-S2.1-Flash".into());
        let gateway = enabled_gateway();
        let registry =
            registry_with_gateway(&agents, Some(&gateway), &[], AgentOverrides::default()).unwrap();
        let descriptor = registry.get("pi").unwrap().descriptor();
        assert_eq!(descriptor.model.as_deref(), Some("Sage-S2.1-Flash"));
        assert!(descriptor.models.iter().any(|m| m == "polymas/polymas"));
    }

    #[test]
    fn disabled_gateway_does_not_touch_pi() {
        let agents = pi_agents();
        let mut gateway = enabled_gateway();
        gateway.enable = Some(false);
        let registry =
            registry_with_gateway(&agents, Some(&gateway), &[], AgentOverrides::default()).unwrap();
        let descriptor = registry.get("pi").unwrap().descriptor();
        assert_eq!(descriptor.model, None);
        assert!(!descriptor.models.iter().any(|m| m == "polymas/polymas"));
    }

    #[test]
    fn gateway_base_url_is_derived_from_listen_and_never_binds_wildcard() {
        let mut gateway = enabled_gateway();
        assert_eq!(
            gateway.pi_base_url_or_default(),
            "http://127.0.0.1:18402/v1"
        );
        gateway.listen = Some("0.0.0.0:19000".into());
        assert_eq!(
            gateway.pi_base_url_or_default(),
            "http://127.0.0.1:19000/v1"
        );
        gateway.listen = Some("[::]:19000".into());
        assert_eq!(gateway.pi_base_url_or_default(), "http://[::1]:19000/v1");
        gateway.pi_base_url = Some("http://ru41-api:4141/v1".into());
        assert_eq!(gateway.pi_base_url_or_default(), "http://ru41-api:4141/v1");
    }
}
