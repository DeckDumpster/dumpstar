//! The official site's public card list,
//! `back.starwarsunlimited.com/api/card-database/cards`: one page of records,
//! each a printing, rewritten as the entries [`crate::official::parse_page`]
//! reads, so one parser derives both this route and the nights landed from the
//! old one.
//!
//! `legacyUid` is the old `cardUid` and `oldSerialID` the old `serialCode`. A
//! printing made after the move has neither and takes the route's own `id`.
//! The route serves no upgrade stat modifier, no artist beyond a card's default
//! printing and no token cards: the apply keeps what the catalog already holds.

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};

/// The three lists every page carries, each paged on its own.
pub const GROUPS: [&str; 3] = ["leaders", "bases", "other"];

/// The inline game icons the repository serves; their file names are what the
/// card text is drawn with.
const ICONS: &str = include_str!("../../../data/remedial/inline-icons/manifest.json");

pub struct Entries {
    pub entries: Vec<Value>,
    pub page_count: u32,
}

/// `None` when `root` is not a page of this route.
pub fn entries(root: &Value) -> Option<Entries> {
    let mut out = Entries {
        entries: Vec::new(),
        page_count: 1,
    };
    let icons = icon_files();
    for group in GROUPS {
        let list = root.get(group)?;
        let pages = list.get("totalPages").and_then(Value::as_u64).unwrap_or(1);
        out.page_count = out.page_count.max(pages as u32);
        for doc in list.get("docs")?.as_array()? {
            out.entries.push(entry(doc, &icons));
        }
    }
    Some(out)
}

/// Every id the page's records already had under the old API.
pub fn card_uids(root: &Value) -> BTreeSet<String> {
    docs(root)
        .flat_map(|d| [d.get("legacyUid"), d.pointer("/card/cardUID")])
        .filter_map(|v| v.and_then(scalar))
        .collect()
}

/// The ids of the records that had none.
pub fn new_ids(root: &Value) -> Vec<String> {
    docs(root)
        .filter(|d| d.get("legacyUid").and_then(scalar).is_none())
        .filter_map(|d| d.get("id").and_then(scalar))
        .collect()
}

fn docs(root: &Value) -> impl Iterator<Item = &Value> {
    GROUPS
        .iter()
        .filter_map(|g| root.get(g)?.get("docs")?.as_array())
        .flatten()
}

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn one(name: Option<Value>) -> Value {
    match name {
        Some(attributes) => json!({"data": {"attributes": attributes}}),
        None => json!({"data": null}),
    }
}

fn names(card: &Value, key: &str) -> Value {
    let list: Vec<Value> = card
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|e| Some(json!({"attributes": {"name": e.get("name")?}})))
        .collect();
    json!({ "data": list })
}

/// The 400px rendition (the width the old API's card format had), else the
/// original.
fn picture(image: Option<&Value>) -> Value {
    let url = image.and_then(|i| {
        i.pointer("/sizes/w400/url")
            .and_then(Value::as_str)
            .or_else(|| i.get("url")?.as_str())
    });
    one(url.map(|u| json!({"url": u.replace(' ', "%20")})))
}

fn entry(doc: &Value, icons: &[(String, String)]) -> Value {
    let card = &doc["card"];
    let reverse = &card["reverse"];
    let kind = card.pointer("/types/0/name").and_then(Value::as_str);
    let mut a = Map::new();

    let legacy = doc.get("legacyUid").and_then(scalar);
    let provisional = legacy.is_none();
    if let Some(uid) = legacy.or_else(|| doc.get("id").and_then(scalar)) {
        a.insert("cardUid".into(), uid.into());
    }
    a.insert("provisionalId".into(), provisional.into());
    if let Some(serial) = doc.get("oldSerialID").and_then(scalar) {
        a.insert("serialCode".into(), serial.into());
    }
    a.insert("number".into(), doc["cardNumber"].clone());
    if let Some(id) = card.get("cardUID").and_then(scalar) {
        a.insert("cardId".into(), format!("{id:0>10}").into());
    }
    for (to, from) in [
        ("title", "title"),
        ("subtitle", "subtitle"),
        ("unique", "unique"),
    ] {
        a.insert(to.into(), card[from].clone());
    }
    a.insert("updatedAt".into(), doc["updatedAt"].clone());

    // The route answers 0 where the old API answered nothing.
    let unit = matches!(kind, Some("Unit" | "Leader"));
    let base = kind == Some("Base");
    let cost = match card.get("cost") {
        _ if base => Value::Null,
        Some(Value::Null) | None if kind == Some("Leader") => reverse["cost"].clone(),
        c => c.cloned().unwrap_or(Value::Null),
    };
    a.insert("cost".into(), cost);
    if unit {
        a.insert("power".into(), card["power"].clone());
    }
    if unit || base {
        a.insert("hp".into(), card["hp"].clone());
    }

    a.insert("expansion".into(), expansion(&doc["set"]));
    let variant = doc.pointer("/variantType/name");
    a.insert(
        "variantTypes".into(),
        json!({"data": variant.map(|n| vec![json!({"attributes": {"name": n}})]).unwrap_or_default()}),
    );
    a.insert(
        "rarity".into(),
        one(doc.pointer("/rarity/name").map(|n| json!({"name": n}))),
    );
    a.insert("type".into(), one(kind.map(|n| json!({"name": n}))));
    for key in ["aspects", "traits", "arenas", "keywords"] {
        a.insert(key.into(), names(card, key));
    }

    let artist = doc.pointer("/artist/name").or_else(|| {
        (card.pointer("/defaultCardPrinting/id") == doc.get("id"))
            .then(|| card.pointer("/defaultCardPrinting/artist/name"))
            .flatten()
    });
    a.insert("artist".into(), artist.cloned().unwrap_or(Value::Null));
    a.insert("artFront".into(), picture(doc.get("cardImage")));
    a.insert("artBack".into(), picture(doc.pointer("/reverse/cardImage")));

    let front = side(card, "abilityText", icons);
    let aux = side(card, "auxiliaryText", icons);
    let mut back = side(reverse, "abilityText", icons);
    back.append(side(reverse, "auxiliaryText", icons));
    let (mut text, mut epic) = (front, Text::default());
    if aux.plain.starts_with("Epic Action") {
        epic = aux;
    } else {
        text.append(aux);
    }
    for (plain, styled, t) in [
        ("text", "textStyled", text),
        ("epicAction", "epicActionStyled", epic),
        ("deployBox", "deployBoxStyled", back),
    ] {
        a.insert(plain.into(), t.plain.into());
        a.insert(styled.into(), t.styled.into());
    }

    json!({"id": doc.get("legacyId").filter(|v| !v.is_null()).unwrap_or(&doc["id"]), "attributes": a})
}

/// The list files a main expansion's Weekly Play cards under `<SET>WP`; the
/// catalog holds them as that expansion's promos ([`crate::official::promo_home`]),
/// so the entry names the expansion.
fn expansion(set: &Value) -> Value {
    let Some(code) = set["code"].as_str() else {
        return one(None);
    };
    let name = set["name"].as_str().unwrap_or(code);
    let main = code
        .strip_suffix("WP")
        .filter(|stem| crate::set_categories::category_for(stem) == Some("Main Expansions"));
    let (code, name) = match main {
        Some(stem) => (stem, name.trim_end_matches(" Weekly Play")),
        None => (code, name),
    };
    one(Some(
        json!({"code": code, "name": name, "sortValue": set["_order"]}),
    ))
}

#[derive(Default)]
struct Text {
    plain: String,
    styled: String,
}

impl Text {
    fn append(&mut self, other: Text) {
        for (into, from) in [
            (&mut self.plain, other.plain),
            (&mut self.styled, other.styled),
        ] {
            if from.is_empty() {
                continue;
            }
            if !into.is_empty() {
                into.push('\n');
            }
            into.push_str(&from);
        }
    }
}

/// One text field of a card side. `…OriginalHtml` is the old API's styled text,
/// kept by the move, and draws the Unique icon where the new HTML draws Cunning;
/// it is read while its words are still the current ones.
fn side(card: &Value, field: &str, icons: &[(String, String)]) -> Text {
    let get = |suffix: &str| card[format!("{field}{suffix}")].as_str().unwrap_or("");
    let (current, original) = (get("_html"), get("OriginalHtml"));
    let migrated = !original.is_empty() && words(original) == words(current);
    let styled = if migrated {
        original.to_string()
    } else {
        with_images(current, icons)
    };
    let plain = plain_text(&styled, !migrated);
    if plain.is_empty() {
        return Text::default();
    }
    Text { plain, styled }
}

/// The letters and digits of `html` outside its tags and icons.
fn words(html: &str) -> String {
    let mut out = String::new();
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        out.push_str(&decode(&rest[..open]));
        let tail = &rest[open..];
        let close = if tail.starts_with("<i ") && tail.contains("data-icon") {
            tail.find("</i>").map(|i| i + 4)
        } else {
            tail.find('>').map(|i| i + 1)
        };
        rest = &tail[close.unwrap_or(tail.len())..];
    }
    out.push_str(&decode(rest));
    out.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// `(icon name, file)` for every icon in the manifest: `icon_<name>_<hash>.png`.
fn icon_files() -> Vec<(String, String)> {
    let manifest: Value = serde_json::from_str(ICONS).unwrap_or_default();
    manifest["icons"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| {
            let file = i["file"].as_str()?;
            Some((icon_name(file)?.to_string(), file.to_string()))
        })
        .collect()
}

fn icon_name(file: &str) -> Option<&str> {
    Some(file.strip_prefix("icon_")?.rsplit_once('_')?.0)
}

/// The new HTML's `<i data-icon="x">x</i>` as the `<img>` the site draws.
fn with_images(html: &str, icons: &[(String, String)]) -> String {
    let mut out = String::new();
    let mut rest = html;
    while let Some(open) = rest.find("<i ") {
        out.push_str(&rest[..open]);
        let tail = &rest[open..];
        let tag_end = tail.find('>').map_or(tail.len(), |i| i + 1);
        let name = tail[..tag_end]
            .split_once("data-icon=\"")
            .and_then(|(_, v)| v.split_once('"'))
            .map(|(v, _)| v);
        match (name, tail.find("</i>")) {
            (Some(name), Some(end)) => {
                let file = icons
                    .iter()
                    .find(|(n, _)| n == name)
                    .map_or_else(|| format!("icon_{name}_.png"), |(_, f)| f.clone());
                out.push_str(&format!("<img src=\"{file}\" alt=\"icon_{name}.png\">"));
                rest = &tail[end + 4..];
            }
            _ => {
                out.push_str(&tail[..tag_end]);
                rest = &tail[tag_end..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// How the old API's plain text wrote an icon: `1 resource`, `exhaust`,
/// `[Heroism]`, `Unique`.
fn icon_word(src: &str) -> Option<String> {
    let file = src.rsplit('/').next()?;
    let name = icon_name(file)?;
    if let Some(n) = name.strip_prefix("cost_") {
        let plural = if n == "1" { "" } else { "s" };
        return Some(format!("{n} resource{plural}"));
    }
    if name == "exhaust" {
        return Some(name.to_string());
    }
    if name.starts_with("unique") {
        return Some("Unique".to_string());
    }
    let mut chars = name.chars();
    let first = chars.next()?.to_uppercase();
    Some(format!("[{first}{}]", chars.as_str()))
}

/// Plain lines from styled HTML. `pad` spaces an icon off the words around it,
/// for the new HTML, which sets them flush.
fn plain_text(html: &str, pad: bool) -> String {
    let mut out = String::new();
    let mut rest = html;
    let mut after_icon = false;
    let push = |out: &mut String, text: &str, after_icon: &mut bool| {
        if text.is_empty() {
            return;
        }
        if *after_icon && pad && text.starts_with(char::is_alphanumeric) {
            out.push(' ');
        }
        *after_icon = false;
        out.push_str(text);
    };
    while let Some(open) = rest.find('<') {
        push(&mut out, &decode(&rest[..open]), &mut after_icon);
        let tail = &rest[open..];
        let Some(end) = tail.find('>') else {
            rest = tail;
            break;
        };
        let tag = &tail[1..end];
        if let Some(word) = tag
            .starts_with("img")
            .then(|| tag.split_once("src=\"")?.1.split_once('"'))
            .flatten()
            .and_then(|(src, _)| icon_word(src))
        {
            if pad && out.ends_with(|c: char| c.is_alphanumeric() || ",:.".contains(c)) {
                out.push(' ');
            }
            out.push_str(&word);
            after_icon = true;
        } else if ["/p", "/li", "br", "br/", "br /"].contains(&tag) {
            out.push('\n');
            after_icon = false;
        }
        rest = &tail[end + 1..];
    }
    push(&mut out, &decode(rest), &mut after_icon);
    out.lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn decode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let found = tail.find(';').filter(|e| *e <= 8).and_then(|end| {
            let name = &tail[1..end];
            let c = match name {
                "nbsp" => ' ',
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                _ => {
                    let n = name.strip_prefix('#')?;
                    let code = match n.strip_prefix('x') {
                        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                        None => n.parse().ok()?,
                    };
                    char::from_u32(code)?
                }
            };
            Some((c, end))
        });
        match found {
            Some((c, end)) => {
                out.push(c);
                rest = &tail[end + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}
