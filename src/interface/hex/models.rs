//! The model selector routes by provider as well as model ID.
mod local;
use super::*;
use crate::settings::AiProvider;
use std::time::Instant;
#[cfg(test)]
use std::thread;

#[derive(PartialEq, Eq)]
pub(super) struct Choice {
    pub provider: AiProvider,
    pub info: ModelInfo,
    url: String,
    on_disk: bool,
}

impl Choice {
    pub fn label(&self) -> String {
        let state = if self.on_disk {
            " (on disk)"
        } else if self.info.loaded {
            ""
        } else {
            " (unloaded)"
        };
        format!("{} · {}{state}", self.provider.label(), self.info.display_label())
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

pub(super) struct Picker {
    selector: Selector,
    labels: std::cell::RefCell<Vec<String>>,
}

impl Picker {
    pub fn new(parent: &WidgetBox, tx: &Sender) -> Result<Self> {
        let selector = Selector::new(parent, 80)?;
        // Keep long filenames in the dropdown without widening the agent pane.
        let combo = selector.combo.combo_box();
        combo
            .text_renderer()
            .renderer()
            .set_property("ellipsize", tk::CellValue::I32(2))?;
        combo
            .text_renderer()
            .renderer()
            .set_property("width-chars", tk::CellValue::I32(15))?;
        combo
            .set_popup_fixed_width(false)
            .map_err(|e| format!("Cannot size model list: {e:?}"))?;
        let choose = tx.clone();
        selector.changed(move |i| {
            let _ = choose.send(Box::new(move |ui| {
                let Some(model) = ui.models.get(i) else {
                    return ui.refresh_models();
                };
                model.select(&mut ui.model.settings);
                ui.model.save_settings()?;
                ui.update_model()
            }));
        });
        Ok(Self {
            selector,
            labels: Default::default(),
        })
    }

    fn open(&self) -> bool {
        self.selector.combo.combo_box().get_popup_shown()
    }

    pub fn set(&self, mut labels: Vec<String>, key: &str) -> Result {
        let index = labels.iter().position(|label| label == key).unwrap_or(labels.len());
        if index == labels.len() {
            labels.push(key.into());
        }
        if *self.labels.borrow() == labels && self.selector.index().ok() == Some(index) {
            return Ok(());
        }
        self.selector.set(&labels, key)?;
        self.selector.combo.widget().set_tooltip_text(None)?;
        self.labels.replace(labels);
        Ok(())
    }
}

#[derive(Debug)]
enum Issue {
    Access(AiProvider),
    Other(String),
}

impl Issue {
    fn message(&self) -> String {
        match self {
            Self::Access(AiProvider::UnslothStudio) => {
                "Studio detected. Check Keyless API access in Studio or the key in Preferences."
                    .into()
            }
            Self::Access(provider) => {
                format!("Check the {} API key in Preferences.", provider.label())
            }
            Self::Other(message) => message.clone(),
        }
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

    fn catalog(self, force_refresh: bool) -> (Vec<Choice>, Option<Issue>) {
        self.catalog_with(force_refresh, local::find)
    }

    fn catalog_with(
        self,
        force_refresh: bool,
        scan: impl FnOnce(AiProvider, &str) -> Vec<Choice>,
    ) -> (Vec<Choice>, Option<Issue>) {
        let mut available = Vec::new();
        let mut failure = None;
        let mut responding = None;
        for url in &self.urls {
            let result = agent::AgentClient::new(self.provider, url, Some(self.key.clone()), 0.)
                .and_then(|client| client.list_models_with_refresh(force_refresh));
            match result {
                Ok(models) => {
                    responding.get_or_insert(url);
                    let rows = agent::selectable_models(models);
                    let loaded = rows.iter().any(|m| m.loaded);
                    if available.is_empty() || loaded {
                        available = rows
                            .into_iter()
                            .map(|info| Choice {
                                provider: self.provider,
                                url: url.clone(),
                                on_disk: false,
                                info,
                            })
                            .collect();
                    }
                    if loaded {
                        break;
                    }
                }
                Err(
                    agent::AgentError::AuthenticationRequired { .. }
                    | agent::AgentError::AuthenticationFailed { .. },
                ) => {
                    return if available.is_empty() {
                        (scan(self.provider, url), Some(Issue::Access(self.provider)))
                    } else {
                        (available, None)
                    };
                }
                Err(agent::AgentError::Request { .. }) => {
                    failure = Some(format!("{} offline", self.provider.label()))
                }
                Err(e) => failure = Some(e.to_string()),
            }
        }
        if !available.is_empty() {
            return (available, None);
        }
        // Even an empty list identifies a working server for the Load button.
        let disk = responding
            .or_else(|| self.urls.first())
            .map_or_else(Vec::new, |url| scan(self.provider, url));
        let error = if responding.is_none() && disk.is_empty() {
            failure.map(Issue::Other)
        } else {
            None
        };
        (disk, error)
    }
}

fn discover(servers: Vec<Server>, force_refresh: bool) -> (Vec<Choice>, Vec<Issue>) {
    let mut choices = Vec::new();
    let mut errors = Vec::new();
    let count = servers.len();
    let (tx, rx) = mpsc::channel();
    for server in servers {
        let tx = tx.clone();
        tk::net(move || server.catalog(force_refresh))
            .run_then(move |outcome| {
                let _ = tx.send(outcome);
            })
            .detach();
    }
    drop(tx);
    for _ in 0..count {
        match rx.recv() {
            Ok(Ok((rows, error))) => {
                choices.extend(rows);
                errors.extend(error);
            }
            Ok(Err(_)) | Err(_) => {
                errors.push(Issue::Other("Model discovery stopped unexpectedly".into()));
            }
        }
    }
    choices.sort_by_key(|row| !row.info.loaded);
    (choices, errors)
}

fn preferred<'a>(rows: &'a [Choice], s: &Settings) -> Option<&'a Choice> {
    if let Some(saved) = s.active_model_key() {
        if let Some(exact) = rows.iter().find(|row| row.selected(s)) {
            return Some(exact);
        }
        // A restarted server may advertise a different ID for a selected GGUF.
        // Only accept an unambiguous filename match from that same provider.
        if let Some(stem) = saved.strip_suffix(".gguf") {
            let mut matches = rows.iter().filter(|row| {
                row.provider == s.ai_provider
                    && !row.on_disk
                    && (row.info.id == stem
                        || row
                            .info
                            .model_path
                            .as_deref()
                            .and_then(|p| Path::new(p).file_name())
                            .and_then(|n| n.to_str())
                            .is_some_and(|name| {
                                name == saved
                                    || name.strip_prefix(stem).is_some_and(|n| {
                                        n.starts_with("-00001-of-") && n.ends_with(".gguf")
                                    })
                            }))
            });
            let first = matches.next()?;
            return matches.next().is_none().then_some(first);
        }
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
            && !self.model_selector.open()
            && !self.effort.combo.combo_box().get_popup_shown()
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
        let _ = tk::submit_net(move || {
            let (rows, errors) = discover(servers, !quiet);
            let _ = tx.send(Box::new(move |ui| {
                if refresh != ui.model_refresh {
                    return Ok(());
                }
                ui.next_discovery = Some(Instant::now() + Duration::from_secs(20));
                if ui.model_selector.open() || ui.effort.combo.combo_box().get_popup_shown() {
                    ui.next_discovery = Some(Instant::now() + Duration::from_secs(1));
                    return Ok(());
                }
                let s = &mut ui.model.settings;
                let mut changed = false;
                if ui.cancel.is_none()
                    && let Some(row) = preferred(&rows, s)
                    && !row.on_disk
                    && (!row.selected(s) || s.active_ai_url() != row.url)
                {
                    row.select(s);
                    ui.model.save_settings()?;
                    changed = true;
                }
                let blocked = errors
                    .iter()
                    .any(|issue| matches!(issue, Issue::Access(AiProvider::UnslothStudio)));
                if changed || rows != ui.models || blocked != ui.studio_blocked {
                    ui.studio_blocked = blocked;
                    ui.models = rows;
                    ui.update_model()?;
                }
                if !quiet {
                    let loaded = ui.models.iter().filter(|row| row.info.loaded).count();
                    let disk = ui.models.iter().filter(|m| m.on_disk).count();
                    let mut status = format!(
                        "{} models found, {loaded} loaded, {disk} on disk",
                        ui.models.len()
                    );
                    for error in errors {
                        status.push_str(" · ");
                        status.push_str(&error.message());
                    }
                    ui.status(status);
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
    fn studio_rejection_is_distinct_from_an_offline_server() {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        let task = thread::spawn(move || {
            let (mut stream, _) = socket.accept().unwrap();
            let _ = BufReader::new(&stream)
                .lines()
                .map_while(|l| l.ok())
                .take_while(|line| !line.is_empty())
                .count();
            write!(
                stream,
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n"
            )
            .unwrap();
        });
        let provider = AiProvider::UnslothStudio;
        let server = Server {
            provider,
            urls: vec![url.clone()],
            key: String::new(),
        };
        let (rows, issue) = server.catalog_with(false, |p, endpoint| {
            assert_eq!(p, provider);
            assert_eq!(endpoint, url);
            vec![]
        });
        task.join().unwrap();
        assert!(rows.is_empty());
        assert!(matches!(
            issue,
            Some(Issue::Access(AiProvider::UnslothStudio))
        ));
    }

    #[test]
    fn studio_uses_resident_models_when_catalog_is_unavailable() {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        let task = thread::spawn(move || {
            let (mut catalog, _) = socket.accept().unwrap();
            let headers: Vec<_> = BufReader::new(&catalog).lines()
                .map_while(|line| line.ok()).take_while(|line| !line.is_empty()).collect();
            assert_eq!(headers[0], "GET /v1/models HTTP/1.1");
            write!(catalog, "HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            let (mut stream, _) = socket.accept().unwrap();
            let headers: Vec<_> = BufReader::new(&stream)
                .lines()
                .map(|s| s.unwrap())
                .take_while(|line| !line.is_empty())
                .collect();
            assert_eq!(headers[0], "GET /api/inference/loaded-models HTTP/1.1");
            assert!(
                headers
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case("Authorization: Bearer test"))
            );
            let data = r#"{"object":"list","data":[{"id":"org/model","loaded":true}]}"#;
            write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{data}",data.len()).unwrap();
        });
        let client =
            agent::AgentClient::new(AiProvider::UnslothStudio, url, Some("test".into()), 0.)
                .unwrap();
        let models = client.list_models().unwrap();
        task.join().unwrap();
        assert!(models[0].loaded);
        assert_eq!(models[0].id, "org/model");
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
        let (rows, errors) = discover(Server::configured(&s), false);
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
    fn empty_strata_server_is_used_for_disk_models() {
        let (url, task) = serve(r#"{"data":[]}"#, "test");
        let server = Server {
            provider: AiProvider::Strata,
            urls: vec!["http://127.0.0.1:0".into(), url.clone()],
            key: "test".into(),
        };
        let (_, error) = server.catalog_with(false, |provider, endpoint| {
            assert_eq!(provider, AiProvider::Strata);
            assert_eq!(endpoint, url);
            Vec::new()
        });
        task.join().unwrap();
        assert!(error.is_none());
    }

    #[test]
    fn disk_selection_reconnects_to_a_unique_server_alias() {
        let (url, task) = serve(
            r#"{"data":[{"id":"live","model_path":"/models/example-00001-of-00002.gguf"}]}"#,
            "test",
        );
        let mut s = Settings::default();
        s.ai_provider = AiProvider::Strata;
        s.set_active_model_key(Some("example.gguf".to_owned()));
        let (rows, _) = discover(vec![Server {
            provider: s.ai_provider,
            urls: vec![url],
            key: "test".into(),
        }], false);
        task.join().unwrap();
        assert_eq!(preferred(&rows, &s).unwrap().info.id, "live");
        s.set_active_model_key(Some("other.gguf".to_owned()));
        assert!(preferred(&rows, &s).is_none());
    }

    #[test]
    fn empty_or_offline_endpoint_does_not_hide_a_running_model() {
        let (empty, a) = serve(r#"{"data":[]}"#, "test");
        let (live, b) = serve(r#"{"data":[{"id":"local"}]}"#, "test");
        let offline = "http://127.0.0.1:0".to_owned();
        let (rows, errors) = discover(vec![
            Server {
                provider: AiProvider::LlamaCpp,
                urls: vec![offline.clone()],
                key: String::new(),
            },
            Server {
                provider: AiProvider::Strata,
                urls: vec![empty, offline, live.clone()],
                key: "test".into(),
            },
        ], false);
        a.join().unwrap();
        b.join().unwrap();
        assert_eq!(errors.len(), 1);
        let mut s = Settings::default();
        s.ai_provider = AiProvider::Strata;
        preferred(&rows, &s).unwrap().select(&mut s);
        assert_eq!(s.active_ai_url(), live);
        assert_eq!(s.active_model_key(), Some("local"));
    }

    #[test]
    fn polystrata_native_merges_loaded_and_unloaded_models_and_replaces_deleted_selection() {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        let task = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = socket.accept().unwrap();
                let lines: Vec<_> = BufReader::new(&stream)
                    .lines()
                    .map_while(|s| s.ok())
                    .take_while(|s| !s.is_empty())
                    .collect();
                let req = lines.first().map(String::as_str).unwrap_or("");
                let body = if req.starts_with("GET /v1/models ") {
                    r#"{"object":"list","data":[{"id":"nemochonk-hf-new","status":{"value":"loaded"},"context_length":204800,"meta":{"instanceId":"inst-1","label":"NemoChonk-Nano-95B-APEX"}}]}"#
                } else if req.starts_with("GET /api/native?refresh=1 ") {
                    r#"{"available":true,"installed":{"models":[{"model":"nemochonk-hf-new","display_name":"NemoChonk-Nano-95B-APEX","ready":true,"partsMissing":0,"missing":[],"context":204800,"images":"off","base_family":"nemochonk"},{"model":"muse-glimmer-hf-new","display_name":"Muse-Glimmer-1.5-30B-Uncensored","ready":true,"partsMissing":0,"missing":[],"context":32768,"images":"off","base_family":"muse-glimmer"},{"model":"broken-download","display_name":"Broken","ready":false,"partsMissing":1,"missing":["part2.gguf"]}]},"instances":[{"id":"inst-1","model":"nemochonk-hf-new","apiModelId":"nemochonk-hf-new","status":"ready","label":"NemoChonk-Nano-95B-APEX"}]}"#
                } else {
                    panic!("Unexpected request: {req}");
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });

        let (rows, errors) = discover(
            vec![Server {
                provider: AiProvider::Strata,
                urls: vec![url],
                key: String::new(),
            }],
            true,
        );
        task.join().unwrap();
        assert!(errors.is_empty());
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].info.id, "nemochonk-hf-new");
        assert!(rows[0].info.loaded);
        assert_eq!(rows[0].info.instance_id.as_deref(), Some("inst-1"));
        assert_eq!(rows[0].label(), "Strata · NemoChonk-Nano-95B-APEX");
        assert_eq!(rows[1].info.id, "muse-glimmer-hf-new");
        assert!(!rows[1].info.loaded);
        assert_eq!(
            rows[1].label(),
            "Strata · Muse-Glimmer-1.5-30B-Uncensored (unloaded)"
        );

        let mut s = Settings::default();
        s.ai_provider = AiProvider::Strata;
        s.set_active_model_key(Some("deleted-old-model".to_owned()));
        let chosen = preferred(&rows, &s).unwrap();
        assert_eq!(chosen.info.id, "nemochonk-hf-new");
    }
}
