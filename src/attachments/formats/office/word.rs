//! Read WordprocessingML through the same bounded package and XML readers
//! as other Office attachments. No file paths, external links or macros.
use super::*;
use std::collections::BTreeMap;

type Props = BTreeMap<String, Value>;

fn attrs(a: &Attrs, keys: &[&str]) -> Value {
    Value::Object(
        keys.iter()
            .filter_map(|&key| {
                let value = a.get(key);
                if value.is_empty() || value.len() > 160 {
                    return None;
                }
                Some((key.to_owned(), json!(value)))
            })
            .collect(),
    )
}
fn property(name: &str, a: &Attrs, parent: &str, p: &mut Props) {
    let v = a.get("val");
    if v.len() > 160 {
        return;
    }
    let (key, value) = match name {
        "rFonts" => (
            "font",
            attrs(
                a,
                &[
                    "ascii",
                    "eastAsia",
                    "hAnsi",
                    "cs",
                    "asciiTheme",
                    "eastAsiaTheme",
                ],
            ),
        ),
        "sz" => {
            if let Ok(n) = v.parse::<u16>() {
                ("size_pt", json!(f64::from(n) / 2.))
            } else {
                return;
            }
        }
        "b" | "i" | "strike" | "keepNext" | "keepLines" | "pageBreakBefore" | "caps" => (
            match name {
                "b" => "bold",
                "i" => "italic",
                _ => name,
            },
            json!(!matches!(v, "false" | "off" | "0")),
        ),
        "jc" => ("align", json!(v)),
        "u" => ("underline", json!(v)),
        "color" | "highlight" | "vertAlign" | "outlineLvl" | "gridSpan" | "vMerge" | "vAlign"
        | "numId" | "ilvl" => (name, json!(v)),
        "spacing" if parent == "pPr" => (
            "spacing",
            attrs(
                a,
                &[
                    "before",
                    "after",
                    "line",
                    "lineRule",
                    "beforeLines",
                    "afterLines",
                ],
            ),
        ),
        "spacing" if parent == "rPr" => ("tracking_twips", json!(v)),
        "ind" => (
            "indent",
            attrs(
                a,
                &[
                    "left",
                    "right",
                    "firstLine",
                    "hanging",
                    "start",
                    "end",
                    "firstLineChars",
                    "hangingChars",
                ],
            ),
        ),
        "shd" => (
            if parent == "tcPr" {
                "cell_fill"
            } else {
                "shading"
            },
            attrs(a, &["fill", "color", "val"]),
        ),
        "top" | "bottom" | "left" | "right" | "between"
            if matches!(parent, "pBdr" | "tcBorders" | "tblBorders") =>
        {
            p.insert(
                format!("{parent}_{name}"),
                attrs(a, &["val", "sz", "color", "space"]),
            );
            return;
        }
        "pgSz" => ("page_twips", attrs(a, &["w", "h", "orient"])),
        "pgMar" => (
            "margins_twips",
            attrs(
                a,
                &[
                    "top", "bottom", "left", "right", "header", "footer", "gutter",
                ],
            ),
        ),
        "cols" => ("columns", attrs(a, &["num", "space"])),
        "tcW" | "tblW" => (name, attrs(a, &["w", "type"])),
        "extent" => ("drawing_emu", attrs(a, &["cx", "cy"])),
        "br" if a.get("type") == "page" => ("page_break", json!(true)),
        _ => return,
    };
    if !value.as_object().is_some_and(|o| o.is_empty()) {
        p.insert(key.to_owned(), value);
    }
}
fn overlay(p: &mut Props, delta: &Props) {
    for (k, v) in delta {
        if let Some(Value::Object(old)) = p.get_mut(k)
            && let Some(props) = v.as_object()
        {
            old.extend(props.clone());
        } else {
            p.insert(k.clone(), v.clone());
        }
    }
}

// numId selects an instance. Its abstract definition supplies the per-level
// pattern, not the paragraph's display text. Never infer a rendered counter.
#[derive(Default)]
struct Numbering {
    instances: HashMap<u32, u32>,
    levels: HashMap<(u32, u8), Props>,
}
impl Numbering {
    fn read(pkg: &mut Package, out: &mut Out) -> Result<Self> {
        let mut lists = Self::default();
        if !pkg.has("word/numbering.xml") {
            return Ok(lists);
        }
        let (mut abstract_id, mut instance, mut level) = (None, None, None);
        xml(
            &pkg.get("word/numbering.xml")?,
            &["numbering"],
            out,
            |event, _| {
                match event {
                    Open("abstractNum", a) => {
                        abstract_id = a.get("abstractNumId").parse::<u32>().ok()
                    }
                    Open("num", a) => instance = a.get("numId").parse::<u32>().ok(),
                    Open("abstractNumId", a) => {
                        if let (Some(id), Ok(reference)) = (instance, a.get("val").parse()) {
                            ensure!(lists.instances.len() < 8192, "Excessive list references");
                            lists.instances.insert(id, reference);
                        }
                    }
                    Open("lvl", a) => level = abstract_id.zip(a.get("ilvl").parse::<u8>().ok()),
                    Open(tag, a) => {
                        if let Some(key) = level {
                            ensure!(lists.levels.len() < 8192, "Excessive list levels");
                            let p = lists.levels.entry(key).or_default();
                            match tag {
                                "numFmt" | "lvlText" | "start" | "lvlJc"
                                    if a.get("val").len() <= 160 =>
                                {
                                    p.insert(tag.into(), json!(a.get("val")));
                                }
                                "rFonts" | "ind" | "sz" => property(tag, &a, "", p),
                                _ => (),
                            }
                        }
                    }
                    Close("lvl") => level = None,
                    Close("num") => instance = None,
                    Close("abstractNum") => abstract_id = None,
                    _ => (),
                }
                Ok(())
            },
        )?;
        Ok(lists)
    }
    fn resolve(&self, p: &Props) -> Option<&Props> {
        let instance = p.get("numId")?.as_str()?.parse::<u32>().ok()?;
        if instance == 0 {
            return None;
        }
        let index = p
            .get("ilvl")
            .and_then(Value::as_str)
            .unwrap_or("0")
            .parse::<u8>()
            .ok()?;
        self.levels.get(&(*self.instances.get(&instance)?, index))
    }
}

#[derive(Default)]
struct Style {
    base: String,
    props: Props,
}
#[derive(Default)]
struct Styles {
    entries: HashMap<String, Style>,
    default: String,
    lists: Numbering,
    global: Props,
}
impl Styles {
    fn read(pkg: &mut Package, out: &mut Out) -> Result<Self> {
        let mut styles = Self {
            lists: Numbering::read(pkg, out)?,
            ..Default::default()
        };
        if !pkg.has("word/styles.xml") {
            return Ok(styles);
        }
        let mut stack = Vec::<String>::new();
        let mut current = None;
        let mut defaults = false;
        xml(&pkg.get("word/styles.xml")?, &["styles"], out, |e, _| {
            match e {
                Open(tag, a) => {
                    let parent = stack.last().map_or("", String::as_str);
                    match tag {
                        "docDefaults" => defaults = true,
                        "style" => {
                            let id = a.get("styleId");
                            ensure!(
                                id.len() <= 128 && styles.entries.len() < 4096,
                                "Excessive style catalog"
                            );
                            if a.get("type") == "paragraph"
                                && matches!(a.get("default"), "1" | "true" | "on")
                            {
                                styles.default = id.into()
                            }
                            current = Some(id.to_owned());
                            styles.entries.insert(id.to_owned(), Style::default());
                        }
                        _ if defaults => property(tag, &a, parent, &mut styles.global),
                        _ => {
                            if let Some(entry) =
                                current.as_ref().and_then(|k| styles.entries.get_mut(k))
                            {
                                if tag == "basedOn" && a.get("val").len() <= 128 {
                                    entry.base = a.get("val").into()
                                } else if matches!(parent, "pPr" | "rPr" | "pBdr" | "numPr") {
                                    property(tag, &a, parent, &mut entry.props)
                                }
                            }
                        }
                    }
                    stack.push(tag.into());
                }
                Close(tag) => {
                    stack.pop();
                    match tag {
                        "style" => current = None,
                        "docDefaults" => defaults = false,
                        _ => (),
                    }
                }
                _ => {}
            }
            Ok(())
        })?;
        Ok(styles)
    }
    fn apply(&self, id: &str, p: &mut Props) -> Result<()> {
        let mut chain = vec![];
        let mut key = id;
        while !key.is_empty() {
            let Some(style) = self.entries.get(key) else {
                break;
            };
            ensure!(
                chain.len() < 32,
                "Cyclic or too deep Word style inheritance"
            );
            chain.push(style);
            key = &style.base;
        }
        for style in chain.into_iter().rev() {
            overlay(p, &style.props)
        }
        Ok(())
    }
}

#[derive(Default)]
struct Table {
    id: usize,
    row: usize,
    col: usize,
    table: Props,
    cell: Props,
}
#[derive(Default)]
struct Paragraph {
    id: usize,
    style: String,
    direct: Props,
    text: String,
    first: Option<Props>,
    run: usize,
    run_style: String,
    run_props: Props,
    mark: Props,
}
impl Paragraph {
    fn resolve(&self, styles: &Styles, empty: bool) -> Result<Props> {
        let mut props = styles.global.clone();
        styles.apply(
            if self.style.is_empty() {
                &styles.default
            } else {
                &self.style
            },
            &mut props,
        )?;
        overlay(&mut props, &self.direct);
        if empty {
            overlay(&mut props, &self.mark)
        } else {
            styles.apply(&self.run_style, &mut props)?;
            overlay(&mut props, &self.run_props)
        }
        if let Some(list) = styles.lists.resolve(&props) {
            props.insert("numbering".into(), json!(list));
        }
        Ok(props)
    }
    fn metadata(&self, style: Props, table: Option<&Table>, textbox: bool) -> Value {
        let mut m = json!({"paragraph":self.id,"style":style});
        if !self.style.is_empty() {
            m["paragraph_style"] = json!(self.style)
        }
        if textbox {
            m["textbox"] = json!(true)
        }
        if let Some(t) = table {
            m["table"] = json!(t.id);
            m["row"] = json!(t.row);
            m["column"] = json!(t.col);
            m["table_style"] = json!(t.table);
            m["cell_style"] = json!(t.cell);
        }
        m
    }
}

pub(super) fn read(pkg: &mut Package, o: &mut Out) -> Result<()> {
    let layout = o.q.unit.as_deref() == Some("layout");
    let styles = Styles::read(pkg, o)?;
    let data = pkg.get("word/document.xml")?;
    if layout {
        let mut section = None;
        let mut number = 0;
        xml(&data, &["document"], o, |e, o| {
            match e {
                Open("sectPr", _) => section = Some(Props::new()),
                Open(name, a) => {
                    if let Some(p) = &mut section {
                        property(name, &a, "sectPr", p)
                    }
                }
                Close("sectPr") => {
                    if let Some(p) = section.take() {
                        number += 1;
                        o.emit(json!({"section":number,"layout":p}), "")?
                    }
                }
                _ => (),
            }
            Ok(())
        })?;
    }
    let mut tables = Vec::<Table>::new();
    let mut paragraphs = Vec::<Paragraph>::new();
    let mut stack = Vec::<String>::new();
    let (mut pno, mut tno, mut skipping) = (0usize, 0usize, 0usize);
    xml(&data, &["document"], o, |e, o| {
        let parent = stack.last().map_or("", String::as_str);
        let textbox = stack.iter().any(|s| s == "txbxContent");
        match e {
            Open(tag, a) => {
                if skipping > 0
                    || matches!(
                        tag,
                        "Fallback" | "del" | "moveFrom" | "pPrChange" | "rPrChange"
                    )
                {
                    skipping += 1;
                    return Ok(());
                }
                match tag {
                    "tbl" => {
                        tno += 1;
                        tables.push(Table {
                            id: tno,
                            ..Default::default()
                        })
                    }
                    "tr" => {
                        if let Some(t) = tables.last_mut() {
                            t.row += 1;
                            t.col = 0
                        }
                    }
                    "tc" => {
                        if let Some(t) = tables.last_mut() {
                            t.col += 1;
                            t.cell.clear()
                        }
                    }
                    "p" => {
                        pno += 1;
                        paragraphs.push(Paragraph {
                            id: pno,
                            ..Default::default()
                        })
                    }
                    _ if matches!(parent, "tcPr" | "tblPr" | "tcBorders" | "tblBorders") => {
                        if let Some(t) = tables.last_mut() {
                            property(
                                tag,
                                &a,
                                parent,
                                if parent.starts_with("tc") {
                                    &mut t.cell
                                } else {
                                    &mut t.table
                                },
                            )
                        }
                    }
                    _ => {
                        if let Some(p) = paragraphs.last_mut() {
                            match tag {
                                "r" => {
                                    p.run += 1;
                                    p.run_style.clear();
                                    p.run_props.clear()
                                }
                                "pStyle" if a.get("val").len() <= 128 => {
                                    p.style = a.get("val").into()
                                }
                                "rStyle" if a.get("val").len() <= 128 => {
                                    p.run_style = a.get("val").into()
                                }
                                "tab" if parent == "r" => p.text.push('\t'),
                                "br" | "cr" => {
                                    p.text.push('\n');
                                    property(tag, &a, parent, &mut p.run_props)
                                }
                                "extent" => property(tag, &a, parent, &mut p.run_props),
                                _ if parent == "rPr" => property(
                                    tag,
                                    &a,
                                    parent,
                                    if p.run == 0 {
                                        &mut p.mark
                                    } else {
                                        &mut p.run_props
                                    },
                                ),
                                _ if matches!(parent, "pPr" | "pBdr" | "numPr") => {
                                    property(tag, &a, parent, &mut p.direct)
                                }
                                _ => (),
                            }
                        }
                    }
                }
                stack.push(tag.into());
            }
            Close(_) if skipping > 0 => skipping -= 1,
            Close(tag) => {
                stack.pop();
                if tag == "r"
                    && let Some(p) = paragraphs.last_mut()
                {
                    if layout {
                        let mut m = p.metadata(p.resolve(&styles, false)?, tables.last(), textbox);
                        m["run"] = json!(p.run);
                        if !p.run_style.is_empty() {
                            m["character_style"] = json!(p.run_style)
                        }
                        o.emit(m, &p.text)?;
                        p.text.clear();
                    } else if p.first.is_none() && !p.text.is_empty() {
                        p.first = Some(p.resolve(&styles, false)?);
                    }
                }
                if tag == "p"
                    && let Some(mut p) = paragraphs.pop()
                    && (!layout || p.run == 0 || !p.text.is_empty())
                {
                    let props = match p.first.take() {
                        Some(v) => v,
                        None => p.resolve(&styles, true)?,
                    };
                    let mut meta = p.metadata(props, tables.last(), textbox);
                    meta["runs"] = json!(p.run);
                    o.emit(meta, &p.text)?;
                }
            }
            Text(s) if skipping == 0 && parent == "t" => {
                if let Some(p) = paragraphs.last_mut() {
                    p.text.push_str(s)
                }
            }
            _ => (),
        }
        Ok(())
    })
}
