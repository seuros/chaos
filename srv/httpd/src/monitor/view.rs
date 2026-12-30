//! Templates, widgets and the stylesheet, all compiled into the binary.
//!
//! A widget is a view model with a template of the same name whose root
//! element carries a stable id; Datastar patches replace it by that id.

use std::sync::LazyLock;

use chaos_snitch::tracing;
use minijinja::value::Serde;
use minijinja::{Environment, UndefinedBehavior, Value};
use rama::error::BoxError;
use rama::http::sse::Event;
use rama::http::sse::datastar::{ElementPatchMode, PatchElements};
use rama::utils::str::NonEmptyStr;
use serde::Serialize;
use sha2::{Digest, Sha256};

mod settings;

macro_rules! sources {
    ($($name:literal),* $(,)?) => {
        &[$(($name, include_str!(concat!("templates/", $name)))),*]
    };
}

const TEMPLATES: &[(&str, &str)] = sources![
    "layout.html",
    "page.html",
    "settings.html",
    "phone.html",
    "partials/connect.html",
    "partials/instructions.html",
    "partials/ui.html",
    "partials/icons.html",
    "widgets/dashboard.html",
    "widgets/settings.html",
    "widgets/machines.html",
    "widgets/summary.html",
    "widgets/machine.html",
    "widgets/mcp_servers.html",
    "widgets/mcp_instructions.html",
    "widgets/instruments.html",
    "widgets/map.html",
    "widgets/attention.html",
    "widgets/sessions.html",
    "widgets/session.html",
    "widgets/feed.html",
    "widgets/entry.html",
];

/// Generated Atlas components first, then only the monitor-specific rules.
const STYLES: &[&str] = &[
    include_str!("assets/atlas-monkey.css"),
    include_str!("assets/monitor.css"),
    include_str!("assets/widgets/map.css"),
];

static ENV: LazyLock<Environment<'static>> = LazyLock::new(|| {
    let mut env = Environment::new();
    env.set_undefined_behavior(UndefinedBehavior::Strict);
    env.add_global("css_version", STYLESHEET.version.as_str());
    env.add_global(
        "theme_toggle",
        Value::from_safe_string(atlas_monkey::assets::head_of(
            "/monitor",
            &[&atlas_monkey::assets::THEME_TOGGLE],
        )),
    );
    // Booleans display as `True`; data attributes and CSS selectors want `true`.
    env.add_filter("flag", |value: bool| if value { "true" } else { "false" });
    for (name, source) in TEMPLATES {
        if let Err(error) = env.add_template(name, source) {
            tracing::error!(template = name, %error, "monitor template does not parse");
        }
    }
    env
});

pub(super) struct Stylesheet {
    pub css: String,
    pub version: String,
}

pub(super) static STYLESHEET: LazyLock<Stylesheet> = LazyLock::new(|| {
    let css = STYLES.join("\n");
    let digest = Sha256::digest(css.as_bytes());
    let version = digest
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Stylesheet { css, version }
});

pub(super) trait Widget: Serialize {
    /// Template `widgets/{NAME}.html`, rendered with this value as `{NAME}`.
    const NAME: &'static str;

    fn render(&self) -> Result<String, minijinja::Error> {
        let context = Value::from_pairs([(Self::NAME, Value::from(Serde(self)))]);
        ENV.get_template(&format!("widgets/{}.html", Self::NAME))?
            .render(context)
    }
}

/// `open`: this viewer may watch without a token, so connect on load.
/// `host`: the machine this page watches, already checked by `host_param`.
pub(super) fn page(
    open: bool,
    host: Option<&str>,
    mobile: bool,
) -> Result<String, minijinja::Error> {
    ENV.get_template("page.html")?.render(minijinja::context! {
        current => "dashboard",
        open,
        mobile,
        endpoint => match host {
            Some(host) => format!("/monitor/events?host={host}"),
            None => "/monitor/events".to_string(),
        },
    })
}

pub(super) fn settings_login(mobile: bool) -> Result<String, minijinja::Error> {
    ENV.get_template("settings.html")?
        .render(minijinja::context! {
            current => "settings",
            mobile,
            settings => None::<Value>,
            endpoint => "/monitor/settings",
        })
}

pub(super) fn settings_page(
    state: &crate::ServerState,
    fragment: bool,
) -> Result<String, minijinja::Error> {
    let template = if fragment {
        "widgets/settings.html"
    } else {
        "settings.html"
    };
    ENV.get_template(template)?.render(minijinja::context! {
        current => "settings",
        mobile => state.mobile.is_some(),
        settings => settings::snapshot(state),
    })
}

pub(crate) fn phone_page() -> Result<String, minijinja::Error> {
    ENV.get_template("phone.html")?
        .render(minijinja::context! { current => "phone", mobile => true })
}

pub(super) type Patch = Result<Event<PatchElements>, BoxError>;

/// Replace the widget whose id the rendered root carries.
pub(super) fn replace(widget: &impl Widget) -> Patch {
    let html = widget.render()?;
    Ok(PatchElements::new(NonEmptyStr::try_from(html)?).try_into_sse_event()?)
}

/// Put a rendered widget first inside `selector`.
pub(super) fn prepend(selector: &'static str, widget: &impl Widget) -> Patch {
    let html = widget.render()?;
    Ok(PatchElements::new(NonEmptyStr::try_from(html)?)
        .with_selector(NonEmptyStr::try_from(selector)?)
        .with_mode(ElementPatchMode::Prepend)
        .try_into_sse_event()?)
}

/// The serialized name of a contract enum, such as a station.
pub(super) fn name(value: &impl Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
