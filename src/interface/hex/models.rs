//! The model selector routes by provider as well as model ID.
use super::*;
use crate::settings::AiProvider;
use std::{thread, time::Instant};

#[derive(PartialEq, Eq)]
pub(super) struct Choice {
    pub provider: AiProvider,
    pub info: ModelInfo,
    url: String,
}

impl Choice {
    pub fn label(&self) -> String {
        let state = if self.info.loaded { "" } else { " (unloaded)" };
        format!("{} · {}{state}", self.provider.label(), self.info.id)
    }

    pub fn selected(&self, s: &Settings) -> bool {
        self.provider == s.ai_provider && Some(self.info.id.as_str()) == s.active_model_key()
    }

    pub fn select(&self, s: &mut Settings) {
        s.ai_provider = self.provider;
        s.set_active_ai_url(self.url.clone());
        s.set_active_model_key(Some(self.info.id.clone()));
    }
}

struct Server {
    provider: AiProvider,
    urls: Vec<String>,
    key: String,
}

impl Server {
    fn configured(s: &Settings) -> Vec<Self> {
        use AiProvider::*;
        let mut providers = vec![UnslothStudio, Strata];
        if s.ai_provider == LlamaCpp {
            providers.push(LlamaCpp);
        }
        providers
            .into_iter()
            .map(|provider| {
                let url = s.ai_url_for(provider);
                let key = s.ai_api_key_for(provider).to_owned();
                // Never try a saved key on another port or overwrite a custom server.
                let mut urls = if url != provider.default_url() || !key.trim().is_empty() {
                    vec![url.to_owned()]
                } else {
                    agent::discovery_candidates(provider, url)
                };
                if std::env::var_os(provider.api_key_env()).is_some() {
                    urls.truncate(1);
                }
                if provider == Strata && s.ai_provider == LlamaCpp {
                    // The two defaults share port 8080. Don't list llama.cpp as Strata.
                    let llama = s.active_ai_url().replace("localhost", "127.0.0.1");
                    urls.retain(|u| u.replace("localhost", "127.0.0.1") != llama);
                }
                Self {
                    provider,
                    urls,
                    key,
                }
            })
            .collect()
    }

    fn query(self) -> std::result::Result<Vec<Choice>, agent::AgentError> {
        let mut failure = None;
        let mut available = None;
        for url in self.urls {
            let client = agent::AgentClient::new(self.provider, &url, Some(self.key.clone()), 0.)?;
            match client.list_models_with_timeout(Duration::from_secs(2)) {
                Ok(models) => {
                    let rows = agent::selectable_models(models);
                    let loaded = rows.iter().any(|m| m.loaded);
                    if available.is_none() || loaded {
                        available = Some(
                            rows.into_iter()
                                .map(|info| Choice {
                                    provider: self.provider,
                                    url: url.clone(),
                                    info,
                                })
                                .collect(),
                        );
                    }
                    if loaded {
                        break;
                    }
                }
                Err(
                    e @ (agent::AgentError::AuthenticationRequired { .. }
                    | agent::AgentError::AuthenticationFailed { .. }),
                ) => return available.map_or(Err(e), Ok),
                Err(e) => failure = Some(e),
            }
        }
        match (available, failure) {
            (Some(rows), _) => Ok(rows),
            (None, Some(e)) => Err(e),
            (None, None) => Ok(Vec::new()),
        }
    }
}

fn discover(servers: Vec<Server>) -> (Vec<Choice>, Vec<String>) {
    let mut choices = Vec::new();
    let mut errors = Vec::new();
    thread::scope(|scope| {
        let jobs: Vec<_> = servers
            .into_iter()
            .map(|server| scope.spawn(move || server.query()))
            .collect();
        for job in jobs {
            match job.join() {
                Ok(Ok(rows)) => choices.extend(rows),
                Ok(Err(e)) => errors.push(e.to_string()),
                Err(_) => errors.push("Model discovery stopped unexpectedly".into()),
            }
        }
    });
    choices.sort_by_key(|row| !row.info.loaded);
    (choices, errors)
}

fn preferred<'a>(rows: &'a [Choice], s: &Settings) -> Option<&'a Choice> {
    if s.active_model_key().is_some() {
        return rows.iter().find(|row| row.selected(s));
    }
    rows.iter()
        .find(|row| row.info.loaded && row.provider == s.ai_provider)
}

impl Ui {
    pub(super) fn refresh_models(&mut self) -> Result {
        self.status("Looking for models…");
        self.start_discovery(false);
        Ok(())
    }

    pub(super) fn poll_models(&mut self) {
        if self.next_discovery.is_some_and(|at| Instant::now() >= at)
            && self.cancel.is_none()
            && self.dialogs.is_empty()
            && !self.model_selector.combo.combo_box().get_popup_shown()
        {
            self.start_discovery(true);
        }
    }

    fn start_discovery(&mut self, quiet: bool) {
        self.next_discovery = None;
        self.model_refresh += 1;
        let refresh = self.model_refresh;
        let servers = Server::configured(&self.model.settings);
        let tx = self.tx.clone();
        thread::spawn(move || {
            let (rows, errors) = discover(servers);
            let _ = tx.send(Box::new(move |ui| {
                if refresh != ui.model_refresh {
                    return Ok(());
                }
                ui.next_discovery = Some(Instant::now() + Duration::from_secs(20));
                if ui.model_selector.combo.combo_box().get_popup_shown() {
                    ui.next_discovery = Some(Instant::now() + Duration::from_secs(1));
                    return Ok(());
                }
                let s = &mut ui.model.settings;
                let mut changed = false;
                if ui.cancel.is_none()
                    && let Some(row) = preferred(&rows, s)
                    && (!row.selected(s) || s.active_ai_url() != row.url)
                {
                    row.select(s);
                    ui.model.save_settings()?;
                    changed = true;
                }
                if changed || rows != ui.models {
                    ui.models = rows;
                    ui.update_model()?;
                }
                if !quiet {
                    if ui.models.is_empty() && !errors.is_empty() {
                        ui.status(errors.join(" · "));
                    } else {
                        let loaded = ui.models.iter().filter(|row| row.info.loaded).count();
                        ui.status(format!("{} models found, {loaded} loaded", ui.models.len()));
                    }
                }
                Ok(())
            }));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    fn serve(data: &'static str, key: &'static str) -> (String, thread::JoinHandle<()>) {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        let task = thread::spawn(move || {
            let (mut stream, _) = socket.accept().unwrap();
            let lines: Vec<_> = BufReader::new(&stream)
                .lines()
                .map(|s| s.unwrap())
                .take_while(|s| !s.is_empty())
                .collect();
            assert_eq!(lines[0], "GET /v1/models HTTP/1.1");
            assert!(
                lines
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case(&format!("Authorization: Bearer {key}")))
            );
            write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",data.len()).unwrap();
        });
        (url, task)
    }

    #[test]
    fn shared_model_ids_keep_separate_providers_and_keys() {
        let (unsloth, a) = serve(
            r#"{"data":[{"id":"shared"},{"id":"adapter","is_lora":true}]}"#,
            "studio",
        );
        let (strata, b) = serve(
            r#"{"models":[{"name":"shared","status":"ready"},{"id":"other","status":"unloaded"}]}"#,
            "strata",
        );
        let mut s = Settings::default();
        s.unsloth_studio_url = unsloth.clone();
        s.strata_url = strata.clone();
        s.unsloth_api_key = "studio".into();
        s.strata_api_key = "strata".into();
        s.set_active_model_key(Some("shared".into()));
        let (rows, errors) = discover(Server::configured(&s));
        a.join().unwrap();
        b.join().unwrap();
        assert!(errors.is_empty());
        assert_eq!(rows.len(), 3);
        assert_eq!(
            preferred(&rows, &s).unwrap().label(),
            "Unsloth Studio · shared"
        );
        rows[1].select(&mut s);
        assert_eq!(preferred(&rows, &s).unwrap().label(), "Strata · shared");
        assert_eq!(s.active_ai_url(), strata);
        assert_eq!(s.active_ai_api_key(), "strata");
        assert_eq!(s.unsloth_studio_url, unsloth);
        assert_eq!(s.unsloth_model.as_deref(), Some("shared"));
        assert!(!rows[2].info.loaded);
        rows[2].select(&mut s);
        assert_eq!(preferred(&rows, &s).unwrap().info.id, "other");
    }

    #[test]
    fn empty_or_offline_endpoint_does_not_hide_a_running_model() {
        let (empty, a) = serve(r#"{"data":[]}"#, "test");
        let (live, b) = serve(r#"{"data":[{"id":"local"}]}"#, "test");
        let offline = "http://127.0.0.1:0".to_owned();
        let (rows, errors) = discover(vec![
            Server {
                provider: AiProvider::UnslothStudio,
                urls: vec![offline.clone()],
                key: String::new(),
            },
            Server {
                provider: AiProvider::Strata,
                urls: vec![empty, offline, live.clone()],
                key: "test".into(),
            },
        ]);
        a.join().unwrap();
        b.join().unwrap();
        assert_eq!(errors.len(), 1);
        let mut s = Settings::default();
        s.ai_provider = AiProvider::Strata;
        preferred(&rows, &s).unwrap().select(&mut s);
        assert_eq!(s.active_ai_url(), live);
        assert_eq!(s.active_model_key(), Some("local"));
    }
}
