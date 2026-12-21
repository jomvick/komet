//! Contexte d'un élément de page capturé par « Add element » : rempli par le
//! script `DescribeAt` (PR 2), émis via [`crate::browser::BrowserSurfaceEvent`]
//! puis indexé dans le composer en bloc `<browser-element>`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ElementContext {
    pub url: String,
    pub title: String,
    pub tag: String,
    pub role: String,
    /// Texte visible de l'élément, tronqué à 200 caractères côté script.
    pub text: String,
    /// Sélecteur robuste généré côté page (`#id`, `[data-testid]`, ou chemin
    /// `:nth-of-type` validé par `querySelectorAll(...).length === 1`).
    pub selector: String,
    /// Source location exposed by framework/dev-build metadata, when available.
    #[serde(default)]
    pub source_location: Option<SourceLocation>,
    /// Attributs utiles à la ré-identification (id, class, name, href,
    /// aria-label, data-testid, placeholder, type).
    #[serde(default)]
    pub attributes: BTreeMap<String, String>,
    /// Quelques styles calculés figés au moment de la sélection.
    #[serde(default)]
    pub computed_styles: BTreeMap<String, String>,
    /// Comment supplied by the user for an annotation draft.
    #[serde(default)]
    pub comment: String,
    /// Cropped screenshot captured when the annotation was created.
    #[serde(default)]
    pub screenshot_path: Option<String>,
    /// True when the selected node contains a sensitive form control.
    #[serde(default)]
    pub contains_sensitive: bool,
    /// Screenshot cropping is disabled when the page shows editable controls.
    #[serde(default)]
    pub has_visible_form_controls: bool,
    /// Rectangle dans la page (pixels CSS).
    #[serde(default)]
    pub x: f32,
    #[serde(default)]
    pub y: f32,
    #[serde(default)]
    pub width: f32,
    #[serde(default)]
    pub height: f32,
    /// `outerHTML` tronqué (≤ 1500 car.), scripts et styles retirés.
    #[serde(default)]
    pub outer_html: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceLocation {
    pub file: String,
    #[serde(default)]
    pub line: Option<u32>,
    #[serde(default)]
    pub column: Option<u32>,
}

/// Rectangle + pastille renvoyés par `probe_at_script` pour le survol du
/// mode sélection (« Add element »).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ElementHover {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    /// Pastille affichée, ex. `button#login · 120×36`.
    #[serde(default)]
    pub label: String,
}

impl ElementContext {
    /// Bloc `<browser-element>` injecté dans le prompt envoyé à l'agent.
    /// Le `outerHTML` prime sur le texte quand il existe.
    pub fn prompt_block(&self) -> String {
        let attr = |name: &str, value: &str| {
            if value.is_empty() {
                String::new()
            } else {
                format!(" {name}=\"{}\"", value.replace('"', "&quot;"))
            }
        };
        let mut block = format!(
            "<browser-element{}{}{}{}{}>",
            attr("url", &self.url),
            attr("title", &self.title),
            attr("selector", &self.selector),
            attr("tag", &self.tag),
            attr("role", &self.role),
        );
        let body = if self.outer_html.is_empty() {
            self.text.as_str()
        } else {
            self.outer_html.as_str()
        };
        block.push('\n');
        block.push_str(body);
        if let Some(location) = &self.source_location {
            block.push_str("\n<source-location");
            block.push_str(&format!(" file=\"{}\"", escape_attribute(&location.file)));
            if let Some(line) = location.line {
                block.push_str(&format!(" line=\"{line}\""));
            }
            if let Some(column) = location.column {
                block.push_str(&format!(" column=\"{column}\""));
            }
            block.push_str(" />");
        }
        if !self.comment.is_empty() {
            block.push_str("\n<comment>");
            block.push_str(&self.comment);
            block.push_str("</comment>");
        }
        if let Some(path) = self.screenshot_path.as_deref() {
            block.push_str(&format!("\n<screenshot>{path}</screenshot>"));
        }
        if !self.computed_styles.is_empty() {
            block.push_str("\n<computed-styles>");
            for (name, value) in &self.computed_styles {
                block.push_str(&format!("\n{name}: {value};"));
            }
            block.push_str("\n</computed-styles>");
        }
        block.push_str("\n</browser-element>");
        block
    }
}

fn escape_attribute(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_block_serializes_context() {
        let ctx = ElementContext {
            url: "https://example.com".into(),
            title: "Example".into(),
            tag: "button".into(),
            role: "button".into(),
            text: "Login".into(),
            selector: "#login".into(),
            source_location: Some(SourceLocation {
                file: "src/components/Login.tsx".into(),
                line: Some(42),
                column: Some(7),
            }),
            outer_html: "<button id=\"login\">Login</button>".into(),
            computed_styles: BTreeMap::from([("color".into(), "rgb(0, 0, 0)".into())]),
            comment: "The button does not respond".into(),
            screenshot_path: Some("/data/annotation.png".into()),
            ..ElementContext::default()
        };
        let block = ctx.prompt_block();
        assert!(block.starts_with("<browser-element"));
        assert!(block.contains("url=\"https://example.com\""));
        assert!(block.contains("selector=\"#login\""));
        assert!(block.contains("<button id=\"login\">Login</button>"));
        assert!(block.contains(
            "<source-location file=\"src/components/Login.tsx\" line=\"42\" column=\"7\" />"
        ));
        assert!(block.contains("<computed-styles>\ncolor: rgb(0, 0, 0);"));
        assert!(block.contains("<comment>The button does not respond</comment>"));
        assert!(block.contains("<screenshot>/data/annotation.png</screenshot>"));
        assert!(block.ends_with("</browser-element>"));
    }

    #[test]
    fn prompt_block_falls_back_to_text_and_escapes_quotes() {
        let ctx = ElementContext {
            title: "Say \"hi\"".into(),
            text: "just text".into(),
            ..ElementContext::default()
        };
        let block = ctx.prompt_block();
        assert!(block.contains("title=\"Say &quot;hi&quot;\""));
        assert!(block.contains("\njust text\n"));
        assert!(!block.contains("outer_html"));
    }

    #[test]
    fn source_location_attributes_are_escaped() {
        let context = ElementContext {
            source_location: Some(SourceLocation {
                file: "src/A&<B\".tsx".into(),
                line: None,
                column: None,
            }),
            ..ElementContext::default()
        };
        assert!(
            context
                .prompt_block()
                .contains("<source-location file=\"src/A&amp;&lt;B&quot;.tsx\" />")
        );
    }

    #[test]
    fn old_annotation_contexts_without_source_location_still_deserialize() {
        let mut legacy = serde_json::to_value(ElementContext::default()).unwrap();
        legacy
            .as_object_mut()
            .expect("context is an object")
            .remove("source_location");
        let context: ElementContext =
            serde_json::from_value(legacy).expect("legacy context remains readable");
        assert!(context.source_location.is_none());
    }
}
