use crate::http::HttpState;
use crate::util::paths::{device_id_text, short_id};
use axum::{Router, extract::State, response::Html, routing::get};
use minijinja::{Environment, context, value::Serde};
use serde::Serialize;
use std::sync::Arc;

#[derive(Serialize)]
pub struct GuiDevice {
    pub id: String,
    pub id_short: String,
    pub name: String,
}

#[derive(Serialize)]
pub struct GuiDir {
    pub id: String,
    pub name: String,
}

pub fn router(state: Arc<HttpState>) -> Router {
    Router::new().route("/", get(index)).with_state(state)
}

pub fn template_engine() -> Environment<'static> {
    let mut engine = Environment::new();
    engine
        .add_template("index.html", include_str!("../../../gui/index.html"))
        .expect("the template is a compile-time constant that always parses");
    engine
}

async fn index(State(state): State<Arc<HttpState>>) -> Html<String> {
    let engine = template_engine();
    let folders = state.store.all_folders().await.unwrap_or_default();
    let dirs: Vec<GuiDir> = folders
        .iter()
        .map(|row| GuiDir {
            id: format!("{:x}", row.folder_id),
            name: row.name.clone(),
        })
        .collect();
    let settings = state.trust.settings().await;
    let tmpl = engine
        .get_template("index.html")
        .expect("template_engine always registers index.html");
    let rendered = tmpl
        .render(context! {
            dirs => Serde(&dirs),
            peers => Serde(&Vec::<GuiDevice>::new()),
            hostname => state.device_name.clone(),
            local_id => Serde(&device_id_text(state.device)),
            local_id_short => Serde(&short_id(state.device.as_bytes())),
            home_path => settings.home_path.display().to_string(),
            version => env!("CARGO_PKG_VERSION"),
        })
        .unwrap_or_default();
    Html(rendered)
}
