//! Declares one web transform: a marker inserted before every `</head>` of
//! `index.html`.

wit_bindgen::generate!({
    path: "../../../../../crates/ferrofin-wasm/wit",
    world: "plugin",
});

struct Recorder;

const ID: &str = "3a9e6b14-52c7-4d08-8f1b-6e0d7c2a9b35";

impl Guest for Recorder {
    fn descriptor() -> PluginDescriptor {
        PluginDescriptor {
            id: ID.to_owned(),
            name: "Web Transform".to_owned(),
            version: "1.0.0".to_owned(),
            description: "Injects a marker into index.html.".to_owned(),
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
        vec![WebTransform {
            path_pattern: "index.html".to_owned(),
            search: "</head>".to_owned(),
            replace: "<script src=\"/marker.js\"></script></head>".to_owned(),
        }]
    }
    fn handle_request(_request: PluginRequest) -> PluginResponse {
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
    fn on_event(_event_name: String, _event_json: String) {}
    fn metadata_lookup(
        _item: ItemSummary,
        _provider_ids: Vec<(String, String)>,
    ) -> Result<Option<MetadataResult>, String> {
        Ok(None)
    }
}

export!(Recorder);
