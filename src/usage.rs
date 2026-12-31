//! Meter accepted OpenAI streams independently of project edits. The host alone
//! supplies the actor, project, model, rates and provider response.
use crate::prelude::*;
use std::collections::BTreeMap;

#[cfg(feature = "microvm")]
pub use write::Meter;

#[cfg(any(feature = "microvm", test))]
mod write {
    use super::*;
    use rusqlite::params;

    #[derive(Clone, Copy, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Rates {
        input: f64,
        cached_input: f64,
        output: f64,
    }

    #[derive(Deserialize)]
    struct LongContext {
        above: u64,
        #[serde(flatten)]
        rates: Rates,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Price {
        #[serde(flatten)]
        rates: Rates,
        long_context: Option<LongContext>,
    }

    impl Price {
        // Standard USD per 1M tokens. Record the estimate with each request
        // so a future price change never rewrites historical estimates.
        // https://developers.openai.com/api/docs/models/gpt-6.3-astra
        fn for_model(model: &str, config: Option<&str>) -> Option<Self> {
            if let Some(raw) = config {
                let Ok(mut prices) = serde_json::from_str::<BTreeMap<String, Self>>(raw) else {
                    tracing::warn!("Could not parse LUMI_OPENAI_RATES. Usage will be unpriced.");
                    return None;
                };
                if let Some(price) = prices.remove(model) {
                    return Some(price);
                }
            }
            (model == "gpt-6.3-astra").then_some(Self {
                rates: Rates {
                    input: 8.,
                    cached_input: 0.4,
                    output: 40.,
                },
                long_context: Some(LongContext {
                    above: 272_000,
                    rates: Rates {
                        input: 16.,
                        cached_input: 0.8,
                        output: 60.,
                    },
                }),
            })
        }

        fn estimate(&self, tokens: &Tokens, response: &Value) -> Option<f64> {
            if !matches!(
                response["service_tier"].as_str(),
                None | Some("default" | "auto" | "standard")
            ) {
                return None;
            }
            let rate = self
                .long_context
                .as_ref()
                .filter(|long| tokens.input > long.above)
                .map_or(self.rates, |long| long.rates);
            if [rate.input, rate.cached_input, rate.output]
                .iter()
                .any(|x| *x < 0.)
            {
                return None;
            }
            // Cache reads and writes are part of input. The gateway uses the
            // default 30m lifetime unless the response reports 12h writes.
            // https://developers.openai.com/api/docs/guides/prompt-caching
            let details = &response["usage"]["input_tokens_details"];
            let writes = &details["cache_write_tokens_details"];
            let long = writes["ttl_12h_tokens"].as_u64().unwrap_or(0);
            let short = tokens.written.checked_sub(long)?;
            if writes["ttl_30m_tokens"]
                .as_u64()
                .is_some_and(|n| n != short)
            {
                return None;
            }
            let plain = tokens.input - tokens.cached - tokens.written;
            let usd = ((plain as f64 + 1.25 * short as f64 + 2.5 * long as f64) * rate.input
                + tokens.cached as f64 * rate.cached_input
                + tokens.output as f64 * rate.output)
                / 1_000_000.;
            usd.is_finite().then_some(usd)
        }
    }

    struct Tokens {
        input: u64,
        cached: u64,
        written: u64,
        output: u64,
        reasoning: u64,
    }

    impl Tokens {
        fn reported(usage: &Value) -> Option<Self> {
            let input = usage["input_tokens"].as_u64()?;
            let output = usage["output_tokens"].as_u64()?;
            let cached = usage["input_tokens_details"]["cached_tokens"]
                .as_u64()
                .unwrap_or(0);
            let written = usage["input_tokens_details"]["cache_write_tokens"]
                .as_u64()
                .unwrap_or(0);
            let reasoning = usage["output_tokens_details"]["reasoning_tokens"]
                .as_u64()
                .unwrap_or(0);
            (cached.checked_add(written)? <= input
                && reasoning <= output
                && input.checked_add(output)? <= i64::MAX as u64)
                .then_some(Self {
                    input,
                    cached,
                    written,
                    output,
                    reasoning,
                })
        }
    }

    pub struct Meter {
        site: Workspace,
        user: String,
        project: MachineId,
    }

    impl Meter {
        pub fn new(site: Workspace, user: String, project: MachineId) -> Self {
            Self {
                site,
                user,
                project,
            }
        }

        // An interruption can end the stream before OpenAI reports counters.
        // Leave the row unpriced and explicitly count it as missing usage.
        pub async fn begin(&self, model: &str) -> Option<Request> {
            let site = self.site.clone();
            let user = self.user.clone();
            let project = self.project;
            let model = model.to_owned();
            let span = tracing::Span::current();
            let started = tokio::task::spawn_blocking(move || -> Result<Request> {
                let _entered = span.entered();
                let db = site.connect()?;
                db.execute(
                    "INSERT INTO model_usage(user_id, project, model) VALUES (?1, ?2, ?3)",
                    params![user, project, model],
                )?;
                let price =
                    Price::for_model(&model, std::env::var("LUMI_OPENAI_RATES").ok().as_deref());
                Ok(Request {
                    site,
                    id: db.last_insert_rowid(),
                    price,
                })
            })
            .await;
            match started {
                Ok(Ok(request)) => Some(request),
                _ => {
                    tracing::warn!("Could not record the start of an OpenAI request.");
                    None
                }
            }
        }
    }

    pub struct Request {
        site: Workspace,
        id: i64,
        price: Option<Price>,
    }

    impl Request {
        pub async fn finish(self, response: &Value) {
            let Some(tokens) = Tokens::reported(&response["usage"]) else {
                tracing::debug!("No valid usage counters reported");
                return;
            };
            tracing::Span::current()
                .record("input_tokens", tokens.input)
                .record("cached_tokens", tokens.cached)
                .record("output_tokens", tokens.output)
                .record("reasoning_tokens", tokens.reasoning);
            let response_id = response["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
            let estimate = self
                .price
                .as_ref()
                .and_then(|rates| rates.estimate(&tokens, response));
            let site = self.site;
            let id = self.id;
            let stored = tokio::task::spawn_blocking(move || -> Result<()> {
                let db = site.connect()?;
                // A replayed provider ID must count exactly once. Clean up the
                // duplicate placeholder without touching the original record.
                let changed = db.execute(
                    "UPDATE OR IGNORE model_usage SET response_id=?2, input_tokens=?3, cached_tokens=?4,
                        cache_write_tokens=?5, output_tokens=?6, reasoning_tokens=?7, estimated_usd=?8
                     WHERE id=?1 AND input_tokens IS NULL",
                    params![
                        id,
                        response_id,
                        i64::try_from(tokens.input)?,
                        i64::try_from(tokens.cached)?,
                        i64::try_from(tokens.written)?,
                        i64::try_from(tokens.output)?,
                        i64::try_from(tokens.reasoning)?,
                        estimate,
                    ],
                )?;
                if changed == 0 {
                    db.execute("DELETE FROM model_usage WHERE id=?1 AND input_tokens IS NULL", [id])?;
                }
                Ok(())
            }).await;
            if !matches!(stored, Ok(Ok(()))) {
                tracing::warn!("Could not save OpenAI usage counters.");
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::store::{Brief, Starter};

        fn reported(id: &str) -> Value {
            json!({
                "id": id, "usage": {
                    "input_tokens": 10000, "output_tokens": 100,
                    "input_tokens_details": { "cached_tokens": 4000, "cache_write_tokens": 5000,
                        "cache_write_tokens_details": { "ttl_30m_tokens": 3000, "ttl_12h_tokens": 2000 } },
                    "output_tokens_details": { "reasoning_tokens": 20 },
                    "total_tokens": 10100
                }
            })
        }

        #[test]
        fn price_includes_cache_writes_once_and_switches_at_context_threshold() {
            let response = reported("a");
            let mut tokens = Tokens::reported(&response["usage"]).unwrap();
            let default = Price::for_model("gpt-6.3-astra", None).unwrap();
            let cost = |rates: &Price, tokens: &Tokens| {
                (rates.estimate(tokens, &response).unwrap() * 1_000_000.).round() as u64
            };
            assert_eq!(
                cost(&default, &tokens),
                1_000 * 8 + 4_000 * 8 / 20 + 3_000 * 10 + 2_000 * 20 + 100 * 40
            );
            tokens.input = 272_000;
            let short = cost(&default, &tokens);
            tokens.input += 1;
            assert_eq!(cost(&default, &tokens), 2 * short + 16 - 100 * 20);
            assert!(Price::for_model("unknown", None).is_none());
            let custom = Price::for_model(
                "custom",
                Some(
                    r#"{"custom":{"input":1,"cachedInput":0.5,"output":2,
                "longContext":{"above":272000,"input":2,"cachedInput":1,"output":4}}}"#,
                ),
            )
            .unwrap();
            assert_eq!(
                cost(&custom, &tokens),
                263_001 * 2 + 4000 + 7_500 + 10_000 + 400
            );
            assert!(
                Tokens::reported(&json!({"input_tokens":1, "output_tokens":0,
                "input_tokens_details":{"cached_tokens":5}}))
                .is_none()
            );
        }

        #[tokio::test]
        async fn provider_usage_survives_without_a_saved_turn_and_is_private() -> Result<()> {
            let dir = tempfile::tempdir()?;
            let site = Workspace::open(dir.path())?;
            let project = |owner, title: &str| -> Result<Meter> {
                let p = site.create_for(
                    Brief {
                        title: title.into(),
                        description: String::new(),
                        starter: Starter::Blank,
                    },
                    owner,
                )?;
                Ok(Meter::new(site.clone(), owner.to_owned(), p.id))
            };
            let groceries = project("alice", "Groceries")?;
            let old = project("alice", "Other")?;
            let private = project("bob", "Private")?;
            let mut priced = groceries.begin("test-model").await.unwrap();
            priced.price = Price::for_model("gpt-6.3-astra", None);
            priced.finish(&reported("a")).await;
            groceries
                .begin("test-model")
                .await
                .unwrap()
                .finish(&reported("a"))
                .await;
            let mut incomplete = old.begin("test-model").await.unwrap();
            incomplete.price = None;
            let mut data = reported("b");
            data["status"] = json!("incomplete");
            incomplete.finish(&data).await;
            site.connect()?
                .execute("UPDATE model_usage SET started=0 WHERE response_id='b'", [])?;
            // Disconnection after HTTP 200, before a terminal usage object.
            groceries.begin("test-model").await.unwrap();
            private
                .begin("test-model")
                .await
                .unwrap()
                .finish(&reported("secret"))
                .await;
            let stats = summary(Workspace::open(dir.path())?, "alice".into()).await?;
            assert!(!stats.to_string().contains("Private"));
            assert_eq!(stats["projects"].as_array().unwrap().len(), 2);
            assert_eq!(stats["projects"][0]["title"], "Groceries");
            assert_eq!(stats["projects"][1]["month"]["requests"], 0);
            assert!(stats["projects"][1]["allTime"]["estimatedUsd"].is_null());
            assert_eq!(stats["month"]["requests"], 2);
            assert_eq!(stats["month"]["missingUsageRequests"], 1);
            assert_eq!(stats["month"]["cachedInputTokens"], 4000);
            assert_eq!(stats["month"]["uncachedInputTokens"], 6000);
            assert_eq!(stats["month"]["cacheWriteTokens"], 5000);
            assert_eq!(stats["month"]["inputTokens"], 10000);
            assert_eq!(stats["month"]["reasoningTokens"], 20);
            assert_eq!(stats["month"]["outputTokens"], 100);
            assert_eq!(stats["allTime"]["requests"], 3);
            assert_eq!(stats["allTime"]["unpricedRequests"], 1);
            assert_eq!(stats["allTime"]["totalTokens"], 20200);
            assert_eq!(stats["allTime"]["estimatedUsd"], 0.0836);
            let empty = summary(site, "other".into()).await?;
            assert_eq!(empty["projects"], json!([]));
            assert_eq!(empty["allTime"]["requests"], 0);
            Ok(())
        }
    }
}

#[derive(Default)]
struct Totals {
    requests: i64,
    missing: i64,
    unpriced: i64,
    input: i64,
    cached: i64,
    written: i64,
    output: i64,
    reasoning: i64,
    usd: f64,
}

impl Totals {
    fn add(&mut self, other: &Self) {
        self.requests += other.requests;
        self.missing += other.missing;
        self.unpriced += other.unpriced;
        self.input += other.input;
        self.cached += other.cached;
        self.written += other.written;
        self.output += other.output;
        self.reasoning += other.reasoning;
        self.usd += other.usd;
    }

    fn json(&self) -> Value {
        let priced = self.requests > self.unpriced + self.missing || self.requests == 0;
        json!({
            "requests": self.requests, "missingUsageRequests": self.missing,
            "unpricedRequests": self.unpriced, "estimatedUsd": priced.then_some(self.usd),
            "inputTokens": self.input, "cachedInputTokens": self.cached,
            "uncachedInputTokens": self.input - self.cached,
            "cacheWriteTokens": self.written, "outputTokens": self.output,
            "reasoningTokens": self.reasoning, "totalTokens": self.input + self.output,
        })
    }
}

#[derive(Default)]
struct Periods {
    month: Totals,
    all: Totals,
}

impl Periods {
    fn add(&mut self, usage: &Totals, current: bool) {
        if current {
            self.month.add(usage);
        }
        self.all.add(usage);
    }
}

pub async fn summary(site: Workspace, user_id: String) -> Result<Value> {
    tokio::task::spawn_blocking(move || {
        let db = site.connect()?;
        let month_start: String = db.query_row("SELECT date('now', 'start of month')", [], |r| r.get(0))?;
        let mut query = db.prepare(
            "SELECT m.project, coalesce(d.body ->> '$.title', 'Deleted project'),
                m.started >= unixepoch(?2) AS current_month,
                count(*), count(*) - count(input_tokens), count(input_tokens) - count(estimated_usd),
                coalesce(sum(input_tokens), 0), coalesce(sum(cached_tokens), 0),
                coalesce(sum(cache_write_tokens), 0), coalesce(sum(output_tokens), 0),
                coalesce(sum(reasoning_tokens), 0), coalesce(sum(estimated_usd), 0.0)
             FROM model_usage m LEFT JOIN drafts d ON d.id=m.project
             WHERE m.user_id=?1 GROUP BY m.project, current_month"
        )?;
        let mut rows = query.query([&user_id, &month_start])?;
        let mut user = Periods::default();
        let mut projects = BTreeMap::<(String, String), Periods>::new();
        while let Some(row) = rows.next()? {
            let current = row.get(2)?;
            let totals = Totals {
                requests: row.get(3)?, missing: row.get(4)?, unpriced: row.get(5)?,
                input: row.get(6)?, cached: row.get(7)?, written: row.get(8)?,
                output: row.get(9)?, reasoning: row.get(10)?, usd: row.get(11)?,
            };
            user.add(&totals, current);
            projects.entry((row.get(1)?, row.get(0)?)).or_default().add(&totals, current);
        }
        let projects: Vec<_> = projects.into_iter().map(|((title,id),p)| {
            json!({"id":id,"title":title,"month":p.month.json(),"allTime":p.all.json()})
        }).collect();
        Ok(json!({
            "monthStart":month_start,"month":user.month.json(),
            "allTime":user.all.json(),"projects":projects,
        }))
    }).await?
}
