//! 办事卡片：ehall 页签与 68 张卡片的归一化、缓存与 launch 票据。
//!
//! 只读；登录/会话复用 `adapters::ehall`。响应字段是前端契约，不把
//! 平台原始 JSON 直接透出。

use crate::{
    adapters::ehall::{EhallClient, EhallConfig},
    bootstrap::config::Config,
};
use anyhow::Result;
use serde::Serialize;
use serde_json::Value;
use std::sync::Mutex;

const CACHE_TTL_SECS: i64 = 600;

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

pub struct AffairsService {
    client: EhallClient,
    cache: Mutex<Option<Cache>>,
}

impl AffairsService {
    pub fn from_config(config: &Config) -> Result<Self> {
        Ok(Self {
            client: EhallClient::new(EhallConfig::from_config(config)?),
            cache: Mutex::new(None),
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
        if card.kind == "form" {
            let (url, expires_at) = self.client.launch_ticket().await?;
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
                            (!id.is_empty() && !name.is_empty()).then_some(AffairsCategory {
                                id,
                                name,
                            })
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
