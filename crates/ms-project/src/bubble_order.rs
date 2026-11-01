/*
File: crates/ms-project/src/bubble_order.rs

Purpose:
The one owner of a chapter's bubble reading order: which bubble comes before which.

Main responsibilities:
- `BubbleOrderMode`: the two orders, their frozen persistence tokens and the per-title setting's
  codec (`from_title_settings` / `write_to_title_settings`);
- the lenient reading of integer `Bubble::extra` values (`bubble_extra_i32`), and with it the
  per-bubble `bubble_order` number (`bubble_order_value`, an INPUT of `BubbleOrderMode::Order`);
- the one comparator (`BubbleOrderMode::compare`), in a key form (`BubbleSortKey`) so callers
  that hold something other than a `Bubble` share it, plus `compare_bubbles` over bubbles.

Key structures:
- BubbleOrderMode, BubbleSortKey

Notes:
- The comparator is a partial key on purpose: equal keys keep their input order, so every caller
  must use a stable sort over the model's order. There is no id tie-break.
- `img_u`, `side`, `id`, the comic type and the reading direction are not inputs of the order.
- The per-title setting is `composition.method` in `settings.json`, on purpose not a `canvas.*`
  key: it is the key titles have always stored, so nothing migrates. A `canvas.*` key could not
  even get a default: the project defaults backfill runs before the settings reader and would
  turn every `order` title into `height`.
*/

use crate::Bubble;
use serde_json::{Map, Value};
use std::cmp::Ordering;

/// `Bubble::extra` key of the per-bubble order number. Frozen: it is stored in the bubbles document.
const BUBBLE_ORDER_KEY: &str = "bubble_order";
/// `settings.json` section holding the per-title mode. Frozen.
const TITLE_SECTION: &str = "composition";
/// Key of the per-title mode inside [`TITLE_SECTION`]. Frozen.
const TITLE_KEY: &str = "method";

/// How a chapter's bubbles are ordered. Every mode is page-first.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Default)]
pub enum BubbleOrderMode {
    /// `(page, img_v)`: top to bottom on each page.
    #[default]
    Height,
    /// `(page, bubble_order, img_v)`: by the user's per-bubble number, height breaks ties.
    Order,
}

impl BubbleOrderMode {
    /// The persistence token. Frozen: titles store it as `composition.method`.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Self::Height => "height",
            Self::Order => "order",
        }
    }

    /// Parses a persistence token, ignoring case and surrounding whitespace. Total: anything
    /// but `order` reads as [`Self::Height`].
    #[must_use]
    pub fn from_key(raw: &str) -> Self {
        if raw.trim().eq_ignore_ascii_case("order") {
            Self::Order
        } else {
            Self::Height
        }
    }

    /// The mode a title stores in its `settings.json` root. A title without the key is
    /// [`Self::Height`].
    #[must_use]
    pub fn from_title_settings(root: &Value) -> Self {
        root.get(TITLE_SECTION).and_then(|section| section.get(TITLE_KEY)).and_then(Value::as_str).map_or_else(Self::default, Self::from_key)
    }

    /// Stores this mode into a `settings.json` root object. Every other key of the section, and
    /// of the root, is kept; a section that is not an object is replaced by a new one.
    pub fn write_to_title_settings(self, root: &mut Map<String, Value>) {
        let mut section = root.get(TITLE_SECTION).and_then(Value::as_object).cloned().unwrap_or_default();
        section.insert(TITLE_KEY.to_string(), Value::String(self.key().to_string()));
        root.insert(TITLE_SECTION.to_string(), Value::Object(section));
    }

    /// Compares two bubbles' keys in this mode. `Equal` means "keep the input order": sort stably.
    #[must_use]
    pub fn compare(self, a: BubbleSortKey, b: BubbleSortKey) -> Ordering {
        match self {
            Self::Height => a.page.cmp(&b.page).then_with(|| a.img_v.total_cmp(&b.img_v)),
            Self::Order => a
                .page
                .cmp(&b.page)
                .then(a.order.cmp(&b.order))
                .then_with(|| a.img_v.total_cmp(&b.img_v)),
        }
    }
}

/// What [`BubbleOrderMode::compare`] looks at, for callers that do not hold a [`Bubble`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BubbleSortKey {
    /// Page index (`Bubble::img_idx`).
    pub page: usize,
    /// The per-bubble number, see [`bubble_order_value`]. Only [`BubbleOrderMode::Order`] reads it.
    pub order: i32,
    /// Image-normalized height of the anchor (`Bubble::img_v`).
    pub img_v: f32,
}

impl BubbleSortKey {
    /// The key of `bubble`.
    #[must_use]
    pub fn of(bubble: &Bubble) -> Self {
        Self { page: bubble.img_idx, order: bubble_order_value(bubble), img_v: bubble.img_v }
    }
}

/// [`BubbleOrderMode::compare`] over two bubbles.
#[must_use]
pub fn compare_bubbles(mode: BubbleOrderMode, a: &Bubble, b: &Bubble) -> Ordering {
    mode.compare(BubbleSortKey::of(a), BubbleSortKey::of(b))
}

/// The per-bubble order number. Absent or unreadable reads as 0.
#[must_use]
pub fn bubble_order_value(bubble: &Bubble) -> i32 {
    bubble_extra_i32(&bubble.extra, BUBBLE_ORDER_KEY, 0)
}

/// Reads an integer `Bubble::extra` value written either as a JSON number or as a string
/// (surrounding whitespace ignored). `default` when the key is absent, the value does not fit an
/// `i32`, or it is anything else.
#[must_use]
pub fn bubble_extra_i32(extra: &Map<String, Value>, key: &str, default: i32) -> i32 {
    let Some(raw) = extra.get(key) else {
        return default;
    };
    match raw {
        Value::Number(v) => v.as_i64().and_then(|iv| i32::try_from(iv).ok()).unwrap_or(default),
        Value::String(v) => v.trim().parse::<i32>().unwrap_or(default),
        _ => default,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A bubble of `page` at height `img_v`, carrying `order` as its raw `bubble_order` value.
    fn bubble(id: i64, page: usize, img_v: f32, order: Option<Value>) -> Bubble {
        let mut extra = Map::new();
        if let Some(order) = order {
            extra.insert(BUBBLE_ORDER_KEY.to_string(), order);
        }
        Bubble { id, img_idx: page, img_u: 0.5, img_v, side: None, bubble_class: None, bubble_type: None, text: String::new(), original_text: String::new(), extra }
    }

    fn sorted_ids(bubbles: &[Bubble], mode: BubbleOrderMode) -> Vec<i64> {
        let mut refs: Vec<&Bubble> = bubbles.iter().collect();
        refs.sort_by(|a, b| compare_bubbles(mode, a, b));
        refs.iter().map(|b| b.id).collect()
    }

    #[test]
    fn persistence_tokens_are_frozen_and_unknown_reads_as_height() {
        assert_eq!(BubbleOrderMode::Height.key(), "height");
        assert_eq!(BubbleOrderMode::Order.key(), "order");
        assert_eq!(BubbleOrderMode::default(), BubbleOrderMode::Height);
        assert_eq!(BubbleOrderMode::from_key("order"), BubbleOrderMode::Order);
        assert_eq!(BubbleOrderMode::from_key("  ORDER "), BubbleOrderMode::Order);
        assert_eq!(BubbleOrderMode::from_key("height"), BubbleOrderMode::Height);
        assert_eq!(BubbleOrderMode::from_key("number"), BubbleOrderMode::Height);
        assert_eq!(BubbleOrderMode::from_key(""), BubbleOrderMode::Height);
    }

    #[test]
    fn title_setting_reads_the_composition_section() {
        assert_eq!(BubbleOrderMode::from_title_settings(&json!({"composition": {"method": "order"}})), BubbleOrderMode::Order);
        assert_eq!(BubbleOrderMode::from_title_settings(&json!({"composition": {"method": "height"}})), BubbleOrderMode::Height);
        assert_eq!(BubbleOrderMode::from_title_settings(&json!({"composition": {"method": "x"}})), BubbleOrderMode::Height);
        assert_eq!(BubbleOrderMode::from_title_settings(&json!({"composition": {"method": 1}})), BubbleOrderMode::Height);
        assert_eq!(BubbleOrderMode::from_title_settings(&json!({"composition": {}})), BubbleOrderMode::Height);
        assert_eq!(BubbleOrderMode::from_title_settings(&json!({})), BubbleOrderMode::Height);
    }

    #[test]
    fn title_setting_write_keeps_the_rest_of_the_section() {
        let mut root = json!({"composition": {"method": "height", "limit": 900}, "OCR": {}});
        let root_obj = root.as_object_mut().expect("the literal is an object");
        BubbleOrderMode::Order.write_to_title_settings(root_obj);
        assert_eq!(root, json!({"composition": {"method": "order", "limit": 900}, "OCR": {}}));

        let mut empty = Map::new();
        BubbleOrderMode::Height.write_to_title_settings(&mut empty);
        assert_eq!(Value::Object(empty), json!({"composition": {"method": "height"}}));
    }

    #[test]
    fn height_is_page_then_img_v_and_ignores_the_number() {
        let bubbles = [
            bubble(1, 1, 0.1, Some(json!(0))),
            bubble(2, 0, 0.9, Some(json!(0))),
            bubble(3, 0, 0.2, Some(json!(9))),
        ];
        assert_eq!(sorted_ids(&bubbles, BubbleOrderMode::Height), [3, 2, 1]);
    }

    #[test]
    fn order_is_page_then_number_then_img_v() {
        let bubbles = [
            bubble(1, 1, 0.1, Some(json!(0))),
            bubble(2, 0, 0.9, Some(json!(1))),
            bubble(3, 0, 0.2, Some(json!(2))),
            bubble(4, 0, 0.1, Some(json!(1))),
        ];
        assert_eq!(sorted_ids(&bubbles, BubbleOrderMode::Order), [4, 2, 3, 1]);
    }

    /// No id tie-break: the input order decides, whichever way the ids run.
    #[test]
    fn equal_keys_keep_the_input_order() {
        let bubbles = [bubble(5, 0, 0.5, None), bubble(2, 0, 0.5, Some(json!(0))), bubble(9, 0, 0.5, None)];
        assert_eq!(sorted_ids(&bubbles, BubbleOrderMode::Height), [5, 2, 9]);
        assert_eq!(sorted_ids(&bubbles, BubbleOrderMode::Order), [5, 2, 9]);
    }

    #[test]
    fn img_v_uses_total_order() {
        let a = BubbleSortKey { page: 0, order: 0, img_v: f32::NAN };
        let b = BubbleSortKey { page: 0, order: 0, img_v: 1.0 };
        assert_eq!(BubbleOrderMode::Height.compare(a, b), a.img_v.total_cmp(&b.img_v));
        assert_eq!(BubbleOrderMode::Order.compare(a, b), a.img_v.total_cmp(&b.img_v));
    }

    #[test]
    fn the_number_reads_leniently() {
        assert_eq!(bubble_order_value(&bubble(1, 0, 0.0, None)), 0);
        assert_eq!(bubble_order_value(&bubble(1, 0, 0.0, Some(json!(7)))), 7);
        assert_eq!(bubble_order_value(&bubble(1, 0, 0.0, Some(json!(" 12 ")))), 12);
        assert_eq!(bubble_order_value(&bubble(1, 0, 0.0, Some(json!("x")))), 0);
        assert_eq!(bubble_order_value(&bubble(1, 0, 0.0, Some(json!(1.5)))), 0);
        assert_eq!(bubble_order_value(&bubble(1, 0, 0.0, Some(json!(i64::MAX)))), 0);
        assert_eq!(bubble_order_value(&bubble(1, 0, 0.0, Some(json!(true)))), 0);
    }

    #[test]
    fn extra_i32_returns_the_callers_default() {
        let mut extra = Map::new();
        extra.insert("bad".to_string(), json!("x"));
        assert_eq!(bubble_extra_i32(&extra, "absent", 3), 3);
        assert_eq!(bubble_extra_i32(&extra, "bad", 4), 4);
    }
}
