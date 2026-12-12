//! Records each delivered event as one `name<TAB>json` line in the state key
//! `events`, and serves the log at `GET /events`.

wit_bindgen::generate!({
    path: "../../../../../crates/ferrofin-wasm/wit",
    world: "plugin",
});

use ferrofin::plugin::host;

struct Recorder;

const ID: &str = "7d1c0f52-3b8e-4a64-9a0e-5c2b1e8d4f10";

impl Guest for Recorder {
    fn descriptor() -> PluginDescriptor {
        PluginDescriptor {
            id: ID.to_owned(),
            name: "Event Recorder".to_owned(),
            version: "1.0.0".to_owned(),
            description: "Records the events it receives.".to_owned(),
        }
    }
    fn default_config() -> String {
        "{}".to_owned()
    }
    fn config_pages() -> Vec<ConfigPage> {
        Vec::new()
    }
    fn declared_egress() -> Vec<String> {
        Vec::new()
    }
    fn web_transforms() -> Vec<WebTransform> {
        Vec::new()
    }
    fn handle_request(request: PluginRequest) -> PluginResponse {
        if request.method == "GET" && request.path == "/events" {
            return PluginResponse {
                status: 200,
                headers: vec![("content-type".to_owned(), "text/plain".to_owned())],
                body: host::get_state("events").unwrap_or_default(),
            };
        }
        PluginResponse { status: 404, headers: Vec::new(), body: Vec::new() }
    }
    fn provider_info() -> Option<ProviderDescriptor> {
        None
    }
    fn remote_images(_item: ItemSummary) -> Result<Vec<ImageCandidate>, String> {
        Ok(Vec::new())
    }
    fn scan_targets() -> Vec<String> {
        Vec::new()
    }
    fn scan_media(_item: ItemSummary) -> Result<(), String> {
        Ok(())
    }
    fn tasks() -> Vec<TaskDescriptor> {
        Vec::new()
    }
    fn run_task(_task_id: String) -> Result<(), String> {
        Ok(())
    }
    fn on_event(event_name: String, event_json: String) {
        if !event_name.starts_with("Playback") {
            return;
        }
        let mut log = host::get_state("events").unwrap_or_default();
        log.extend_from_slice(format!("{event_name}\t{event_json}\n").as_bytes());
        let _ = host::set_state("events", Some(&log));
    }
    fn metadata_lookup(
        _item: ItemSummary,
        _provider_ids: Vec<(String, String)>,
    ) -> Result<Option<MetadataResult>, String> {
        Ok(None)
    }
}

export!(Recorder);
