use axum::{Router, response::Html, routing::get};
use minijinja::Environment;

pub fn router() -> Router {
    Router::new().route("/", get(index))
}

fn template_engine() -> Environment<'static> {
    let mut engine = Environment::new();
    engine
        .add_template("index.html", include_str!("../../../gui/index.html"))
        .expect("the template is a compile-time constant that always parses");
    engine
}

async fn index() -> Html<String> {
    let engine = template_engine();
    let tmpl = engine
        .get_template("index.html")
        .expect("template_engine always registers index.html");
    Html(tmpl.render(()).unwrap_or_default())
}
