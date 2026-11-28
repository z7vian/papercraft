//! Word documents. The file is laid out once when it opens; every page is then drawn from that
//! retained layout, and the engine keeps the display list it converts that layout to, building only the
//! pages asked for, so drawing or reading page N costs one page, not the whole document.

use std::borrow::Cow;
use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{Cursor, Read};

use betteroffice_docx::fonts::{FontLoading, FontManager, FontSource, LastResortOffice, embedded_font_definitions};
use docx_edit::EngineSession;
use docx_layout::display_list::{
    BorderOwner, DisplayList, DisplayPage, DocAttrs, PARAGRAPH_MARK_FACE, Primitive, TextRunPrimitive,
    UnreadableDisplayInput,
};
use docx_layout::measure_blocks::FontRequirement;
use docx_raster::{FontChains, GlyphCache, ImageCache, ImageMap, RenderResources, RenderedPage};
use ooxml_text::{FontId, FontStore};
use serde_json::{Number, Value, json};

use super::{Pages, bad};
use crate::CoreError;

/// Space between pages in the layout's page coordinates, as the engine's own renderer asks for.
const PAGE_GAP: f64 = 24.0;

/// Pages the engine's display list keeps built between calls; past this the page used longest ago is released,
/// so a long document holds a few pages' primitives, not every page's.
const BUILT_PAGES: usize = 6;

pub(crate) struct Words {
    engine: EngineSession,
    pages: u32,
    /// Font ids the layout measured with, by chain key; drawing a page shapes its text with them.
    layout_chains: BTreeMap<String, Vec<u32>>,
    fonts: RefCell<Fonts>,
    /// Glyph outlines and decoded pictures, kept so later pages reuse what earlier ones extracted.
    caches: RefCell<(GlyphCache, ImageCache)>,
    /// Pages built in the engine's display list, the one used longest ago first.
    built: RefCell<VecDeque<usize>>,
    /// The blocks each page places, read from the retained layout the first time page text needs them.
    blocks: OnceCell<Vec<PageBlocks>>,
    /// How many blocks of a page the display-list conversion could not read, by page, once a page was counted.
    skipped: RefCell<HashMap<usize, u32>>,
}

impl Words {
    pub(super) fn open(bytes: &[u8]) -> Result<Self, CoreError> {
        let has_metafiles = has_metafiles(bytes)?;
        let bytes = drawable_package(bytes)?;
        let (envelope, parts) = docx_parse::parse_docx_s9_wire_parts_with_limits(
            &bytes,
            docx_parse::S9ParseOptions { source_ordinals: true, ..Default::default() },
            &docx_parse::xml::ParseLimits::default(),
        )
        .map_err(|e| bad("document", e))?;
        let package = layout_package(&envelope.document.package).map_err(|e| bad("document", e))?;
        let mut fonts = Fonts::new()?;
        fonts.register_embedded(&parts);
        if has_metafiles {
            fonts.resolve(&metafile_requirements())?;
        }
        let engine = EngineSession::new(1);
        docx_edit::seed_from_parsed_docx(engine.doc(), envelope, parts, &bytes).map_err(|e| bad("document", e))?;

        let mut request = docx_edit::layout_request::region_layout_request(&package, PAGE_GAP);
        request["measurement"] = docx_edit::layout_request::measurement(&package);
        let requirements = engine
            .layout_font_requirements_json(&request.to_string())
            .map_err(|e| bad("document", e))?;
        let requirements = font_requirements(&requirements)?;
        fonts.resolve(&requirements)?;
        let layout_chains = fonts.layout_chains(&requirements);
        request["measurement"]["fontChains"] = json!(layout_chains);
        let request = request.to_string();
        docx_layout::with_measure_font_store(&mut fonts.store, || engine.layout_document_with_regions_retained(&request))
            .map_err(|e| bad("document", e))?;
        let pages = u32::try_from(engine.stats().retained_pages).map_err(|e| bad("document", e))?;
        let words = Self {
            engine,
            pages,
            layout_chains,
            fonts: RefCell::new(fonts),
            caches: RefCell::new((GlyphCache::default(), ImageCache::default())),
            built: RefCell::new(VecDeque::new()),
            blocks: OnceCell::new(),
            skipped: RefCell::new(HashMap::new()),
        };
        words.build_display()?;
        Ok(words)
    }

    /// Converts the retained layout to the engine's display list, building only the pages already built (none at
    /// open); [`Self::build_page`] builds the rest one at a time. After an edit the engine rebuilds the built pages
    /// the edit changed.
    fn build_display(&self) -> Result<(), CoreError> {
        let headers_footers: Value = match self.engine.retained_headers_footers_json().map_err(|e| bad("document", e))? {
            Some(json) => serde_json::from_str(&json).map_err(|e| bad("document", e))?,
            None => Value::Null,
        };
        let extras = json!({ "headersFooters": headers_footers, "fontChains": self.layout_chains }).to_string();
        let engine = &self.engine;
        engine.set_display_window(Some(0..0));
        let mut fonts = self.fonts.borrow_mut();
        docx_layout::with_measure_font_store(&mut fonts.store, || {
            engine.build_display_list_frame(&extras, engine.stats().frame_epoch)
        })
        .map_err(|e| bad("document", e))?;
        Ok(())
    }

    /// Builds `page` in the engine's display list unless it is built, releasing the page used longest ago past
    /// [`BUILT_PAGES`].
    fn build_page(&self, page: usize) -> Result<(), CoreError> {
        let engine = &self.engine;
        let mut built = self.built.borrow_mut();
        built.retain(|&other| other != page);
        built.push_back(page);
        let unbuilt = engine.with_display_list(|list| list.pages.get(page).is_some_and(|shown| shown.unbuilt));
        if unbuilt != Some(false) {
            let mut fonts = self.fonts.borrow_mut();
            docx_layout::with_measure_font_store(&mut fonts.store, || {
                engine.build_display_pages_frame(&[page], engine.stats().frame_epoch)
            })
            .map_err(|e| bad("document", e))?;
        }
        while built.len() > BUILT_PAGES {
            let Some(old) = built.pop_front() else { break };
            if old < self.pages as usize {
                // Releasing only frees memory: an empty reply (the engine kept the page) or a refusal leaves the page
                // built, which costs nothing but its primitives.
                let _ = engine.release_display_pages_frame(&[old], engine.stats().frame_epoch);
            }
        }
        Ok(())
    }

    /// `read` over the engine's display list with `page` built.
    fn with_page<T>(&self, page: usize, read: impl FnOnce(&DisplayList) -> Result<T, CoreError>) -> Result<T, CoreError> {
        self.build_page(page)?;
        self.engine.with_display_list(read).unwrap_or_else(|| Err(bad("document", "its pages were not converted")))
    }

    /// The retained layout's display list with only `page` built and its text left unshaped, since reading text
    /// needs no glyphs; with how many of the page's blocks the conversion could not read, kept for
    /// `Pages::skipped_on_page`. Page text reads this list rather than drawing's, whose builds shape every run.
    // Limit: the engine converts the whole layout for this list on every call, so reading every page's text costs
    // the document once per page; an engine entry point building unshaped pages from its retained conversion (or
    // reporting the unreadable blocks of the drawing list) lifts it.
    fn text_list(&self, page: usize) -> Result<(DisplayList, u32), CoreError> {
        let (list, unreadable) =
            self.engine.retained_page_display_list(&BTreeMap::new(), page).map_err(|e| bad("document", e))?;
        let skipped = unreadable_on(self.page_blocks()?.get(page), page, &unreadable);
        self.skipped.borrow_mut().insert(page, skipped);
        Ok((list, skipped))
    }

    /// The retained region layout as JSON: `{"layout":{"pages":[…]},"headersFooters":…}`.
    fn retained_layout(&self) -> Result<Value, CoreError> {
        let layout = self.engine.retained_layout_json().map_err(|e| bad("document", e))?;
        serde_json::from_str(&layout).map_err(|e| bad("document", e))
    }

    /// The blocks each page of the retained layout places.
    fn page_blocks(&self) -> Result<&[PageBlocks], CoreError> {
        if self.blocks.get().is_none() {
            let _ = self.blocks.set(page_blocks(&self.retained_layout()?));
        }
        Ok(self.blocks.get().map_or(&[], Vec::as_slice))
    }

    /// The body text the engine reads for page `index`: body paragraphs and table cells, one per line.
    fn body_text(&self, index: u32) -> Result<String, CoreError> {
        let texts = self.engine.page_texts_json(&[index as usize]).map_err(|e| bad("document", e))?;
        let texts: Value = serde_json::from_str(&texts).map_err(|e| bad("document", e))?;
        let paragraphs = texts[0]["paragraphs"].as_array().into_iter().flatten();
        Ok(paragraphs.filter_map(|paragraph| paragraph["text"].as_str()).collect::<Vec<_>>().join("\n"))
    }

    // Limit: a picture only linked to a file outside the document (`r:link` with no embedded copy) draws as the
    // engine's grey box, since the document holds no bytes for it; reading linked files the user grants access to
    // and supplying them through `ImageMap` lifts it.
    /// Page `index` drawn at `scale`, with what it could not draw; `None` past the last page.
    fn draw(&self, index: u32, scale: f32) -> Result<Option<RenderedPage>, CoreError> {
        if index >= self.pages {
            return Ok(None);
        }
        let page = index as usize;
        self.with_page(page, |list| {
            let mut fonts = self.fonts.borrow_mut();
            // Runs layout could not shape are painted from their CSS font, so their faces load now.
            fonts.resolve(&display_requirements(list, page))?;
            let mut caches = self.caches.borrow_mut();
            let (glyphs, images) = &mut *caches;
            // Pictures reach the display list as `data:` URLs, so no relationship needs bytes supplied here.
            let supplied = ImageMap::new();
            let resources = RenderResources::new(&fonts.store, &fonts.chains, &supplied);
            docx_raster::render_page_cached_scaled(list, page, &resources, glyphs, images, scale)
                .map(Some)
                .map_err(|e| bad("document", e))
        })
    }
}

impl Pages for Words {
    fn page_count(&self) -> Option<u32> {
        Some(self.pages)
    }

    fn render(&self, index: u32, scale: f32) -> Result<Option<Vec<u8>>, CoreError> {
        Ok(self.draw(index, scale)?.map(|page| page.bytes))
    }

    /// Headers first, then the body, text boxes in position order, notes, and footers; one paragraph per line.
    fn page_text(&self, index: u32) -> Result<Option<String>, CoreError> {
        if index >= self.pages {
            return Ok(None);
        }
        let page = index as usize;
        let body = self.body_text(index)?;
        let (list, _) = self.text_list(page)?;
        let Some(shown) = list.pages.get(page) else {
            return Ok(Some(body));
        };
        let no_blocks = PageBlocks::default();
        let blocks = self.page_blocks()?.get(page).unwrap_or(&no_blocks);
        let mut parts: Vec<String> = shown.header.iter().flat_map(|band| region_texts(&band.primitives)).collect();
        if !body.is_empty() {
            parts.push(body);
        }
        parts.extend(text_box_texts(shown, &blocks.body));
        parts.extend(shown.note_areas.iter().flat_map(|area| region_texts(&area.primitives)));
        parts.extend(shown.footer.iter().flat_map(|band| region_texts(&band.primitives)));
        Ok(Some(parts.join("\n")))
    }

    fn skipped_on_page(&self, index: u32) -> Result<u32, CoreError> {
        if index >= self.pages {
            return Ok(0);
        }
        let page = index as usize;
        if let Some(&skipped) = self.skipped.borrow().get(&page) {
            return Ok(skipped);
        }
        Ok(self.text_list(page)?.1)
    }
}

/// The blocks one page of the layout places, by their display key.
#[derive(Default)]
struct PageBlocks {
    /// Body paragraphs and tables: the blocks whose text the engine's page text reads.
    body: HashSet<String>,
    /// Every block with a fragment on the page.
    all: HashSet<String>,
}

/// The blocks each page of a retained layout (`{"layout":{"pages":[{"fragments":[…]}]}}`) places.
fn page_blocks(reply: &Value) -> Vec<PageBlocks> {
    let pages = reply["layout"]["pages"].as_array().into_iter().flatten();
    pages
        .map(|page| {
            let mut blocks = PageBlocks::default();
            for fragment in page["fragments"].as_array().into_iter().flatten() {
                let key = match &fragment["blockId"] {
                    Value::String(key) => key.clone(),
                    Value::Number(id) => number_key(id),
                    _ => continue,
                };
                if matches!(fragment["kind"].as_str(), Some("paragraph" | "table")) {
                    blocks.body.insert(key.clone());
                }
                blocks.all.insert(key);
            }
            blocks
        })
        .collect()
}

/// A numeric block id as the display list keys it: an integral number reads as an integer.
fn number_key(id: &Number) -> String {
    match id.as_f64() {
        Some(id) if id.fract() == 0.0 && id.abs() <= i64::MAX as f64 => (id as i64).to_string(),
        _ => id.to_string(),
    }
}

/// How many blocks of `page` the display-list conversion could not read: fragments it left off the page, and blocks
/// it could not read at all that the page places.
fn unreadable_on(blocks: Option<&PageBlocks>, page: usize, unreadable: &[UnreadableDisplayInput]) -> u32 {
    let on_page = unreadable.iter().filter(|entry| match entry.page {
        Some(on) => on == page,
        None => blocks.is_some_and(|blocks| blocks.all.contains(&entry.block)),
    });
    let blocks: HashSet<&str> = on_page.map(|entry| entry.block.as_str()).collect();
    u32::try_from(blocks.len()).unwrap_or(u32::MAX)
}

/// A run of text a page paints, and where.
struct Piece<'a> {
    text: &'a str,
    /// The display key of the paragraph it belongs to.
    paragraph: Option<String>,
    left: f64,
    right: f64,
    baseline: f64,
}

/// The text `primitive` paints, with its attributes. List markers and hidden text are left out, as the engine's
/// body text leaves them out.
fn piece(primitive: &Primitive) -> Option<(Piece<'_>, &DocAttrs)> {
    let (text, attrs, hidden, left, right, baseline) = match primitive {
        Primitive::Text(run) => {
            let left = px(&run.x);
            (run.text.as_str(), &run.attrs, run.hidden, left, left + px(&run.width), px(&run.baseline_y))
        }
        Primitive::GlyphRun(run) => {
            let (left, baseline) = run.glyphs.first().map_or((0.0, 0.0), |glyph| (glyph.x, glyph.y));
            let right = run.glyphs.last().map_or(left, |glyph| glyph.x + glyph.advance);
            (run.text.as_str(), &run.attrs, run.hidden, left, right, baseline)
        }
        _ => return None,
    };
    if text.is_empty() || hidden || attrs.list_marker == Some(true) {
        return None;
    }
    let paragraph = attrs.block_key.clone().or_else(|| attrs.block_id.as_ref().map(number_key));
    Some((Piece { text, paragraph, left, right, baseline }, attrs))
}

fn px(value: &Number) -> f64 {
    value.as_f64().unwrap_or(0.0)
}

/// Baselines closer than this sit on one line.
const SAME_LINE: f64 = 1.0;
/// A wider space between two runs of one line is a tab stop.
const TAB_GAP: f64 = 2.0;

/// The paragraphs `pieces` spell, in their order, one string each; whitespace-only paragraphs are left out. Runs of
/// one paragraph join as they are on a line, with a tab across a gap, and with a space across a line break.
fn paragraph_texts<'a>(pieces: impl IntoIterator<Item = Piece<'a>>) -> Vec<String> {
    let mut paragraphs: Vec<String> = Vec::new();
    let mut last: Option<Piece<'a>> = None;
    for piece in pieces {
        let separator = match &last {
            Some(previous) if previous.paragraph == piece.paragraph => {
                let same_line = (piece.baseline - previous.baseline).abs() < SAME_LINE;
                Some(if !same_line {
                    Some(' ')
                } else if piece.left - previous.right > TAB_GAP {
                    Some('\t')
                } else {
                    None
                })
            }
            _ => None,
        };
        match (separator, paragraphs.last_mut()) {
            (Some(separator), Some(text)) => {
                if let Some(separator) = separator
                    && !text.ends_with(char::is_whitespace)
                    && !piece.text.starts_with(char::is_whitespace)
                {
                    text.push(separator);
                }
                text.push_str(piece.text);
            }
            _ => paragraphs.push(piece.text.to_owned()),
        }
        last = Some(piece);
    }
    paragraphs.retain(|text| text.chars().any(|c| !c.is_whitespace()));
    paragraphs
}

/// The paragraphs a header, footer or note area paints.
fn region_texts(primitives: &[Primitive]) -> Vec<String> {
    paragraph_texts(primitives.iter().filter_map(|primitive| piece(primitive).map(|(piece, _)| piece)))
}

/// The paragraphs of the text boxes and shapes `page` paints in its body, box by box from the top and then from the
/// left. Text belongs to a box when it sits in an inline shape, or outside table cells in a paragraph the page's body
/// does not place (`body`); a box starts at its shape or border, else at its first text.
// Limit: a shape placed as a block of a table cell reads as cell text, which the engine's body text leaves out; telling
// it apart by the `shape-text` clip group the display list stamps on grouped shape text lifts it.
fn text_box_texts(page: &DisplayPage, body: &HashSet<String>) -> Vec<String> {
    let mut boxes: Vec<((f64, f64), Vec<Piece<'_>>)> = Vec::new();
    // Whether the last box takes the next text, and where the next box starts when a container opened it.
    let mut open = false;
    let mut origin: Option<(f64, f64)> = None;
    let watermark = page.watermark_primitive_count.unwrap_or(0);
    for primitive in page.primitives.iter().skip(watermark) {
        match primitive {
            Primitive::Shape(shape) => {
                open = false;
                origin = Some((px(&shape.y), px(&shape.x)));
                continue;
            }
            Primitive::Line(line) if line.border_owner == Some(BorderOwner::TextBox) => {
                open = false;
                origin = Some((px(&line.y1), px(&line.x1)));
                continue;
            }
            _ => {}
        }
        let Some((piece, attrs)) = piece(primitive) else {
            continue;
        };
        let in_box = attrs.inline_shape_atom == Some(true)
            || (attrs.cell.is_none() && piece.paragraph.as_ref().is_some_and(|key| !body.contains(key)));
        if !in_box {
            open = false;
            origin = None;
            continue;
        }
        match boxes.last_mut() {
            Some((_, pieces)) if open => pieces.push(piece),
            _ => {
                let at = origin.take().unwrap_or((piece.baseline, piece.left));
                boxes.push((at, vec![piece]));
                open = true;
            }
        }
    }
    boxes.sort_by(|(a, _), (b, _)| a.0.round().total_cmp(&b.0.round()).then(a.1.total_cmp(&b.1)));
    boxes.into_iter().flat_map(|(_, pieces)| paragraph_texts(pieces)).collect()
}

/// The package fields the region layout request reads.
fn layout_package(package: &docx_parse::S9PackageWire) -> Result<Value, serde_json::Error> {
    let notes = |notes: &Option<Vec<_>>| -> Vec<Value> {
        notes.iter().flatten().map(|note: &docx_parse::Note| json!({"id": note.id, "noteType": note.note_type})).collect()
    };
    let mut document = serde_json::Map::new();
    if let Some(sections) = &package.document.sections {
        document.insert("sections".into(), serde_json::to_value(sections)?);
    }
    if let Some(properties) = &package.document.final_section_properties {
        document.insert("finalSectionProperties".into(), serde_json::to_value(properties)?);
    }
    let mut value = json!({
        "document": document,
        "theme": serde_json::to_value(&package.theme)?,
        "settings": serde_json::to_value(&package.settings)?,
        "footnotes": notes(&package.footnotes),
        "endnotes": notes(&package.endnotes),
    });
    if let Some(styles) = &package.styles {
        value["styles"] = serde_json::to_value(styles)?;
    }
    Ok(value)
}

fn font_requirements(json: &str) -> Result<Vec<FontRequirement>, CoreError> {
    let values: Vec<Value> = serde_json::from_str(json).map_err(|e| bad("document", e))?;
    Ok(values
        .iter()
        .map(|value| FontRequirement {
            key: value["key"].as_str().unwrap_or_default().to_owned(),
            family: value["family"].as_str().unwrap_or(DEFAULT_FAMILY).to_owned(),
            bold: value["bold"].as_bool().unwrap_or(false),
            italic: value["italic"].as_bool().unwrap_or(false),
            scripts: value["scripts"].as_array().into_iter().flatten().filter_map(|s| s.as_str().map(str::to_owned)).collect(),
            characters: Default::default(),
        })
        .collect())
}

/// The faces the text runs of `page` paint with when layout left them unshaped.
fn display_requirements(list: &DisplayList, page: usize) -> Vec<FontRequirement> {
    let Some(page) = list.pages.get(page) else {
        return Vec::new();
    };
    let regions = [&page.header, &page.footer].into_iter().flatten().map(|region| &region.primitives);
    std::iter::once(&page.primitives)
        .chain(regions)
        .chain(page.note_areas.iter().map(|area| &area.primitives))
        .flatten()
        .filter_map(|primitive| match primitive {
            Primitive::Text(run) => text_requirement(run),
            _ => None,
        })
        .collect()
}

/// A run's face from its CSS font shorthand (`"bold italic 14.67px 'Calibri', sans-serif"`).
fn text_requirement(run: &TextRunPrimitive) -> Option<FontRequirement> {
    let (style, family) = run.font.split_once("px")?;
    let family = family.trim().split(',').next().unwrap_or_default().trim_matches(['\'', '"']);
    let bold = style
        .split_whitespace()
        .any(|word| matches!(word, "bold" | "bolder") || word.parse::<u16>().is_ok_and(|weight| weight >= 600));
    let italic = style.split_whitespace().any(|word| matches!(word, "italic" | "oblique"));
    let own = ooxml_text::paragraph_scripts_with_han_fallback([run.text.as_str()], false);
    let scripts = match run.scripts.as_deref().filter(|scripts| !scripts.is_empty()) {
        None => own,
        Some(paragraph) => {
            let regional = paragraph.iter().any(|script| matches!(script.as_str(), "cjk-jp" | "cjk-kr" | "cjk-tc"));
            let mut scripts = paragraph.clone();
            for script in own {
                if !(regional && script == "cjk-sc") && !scripts.contains(&script) {
                    scripts.push(script);
                }
            }
            scripts
        }
    };
    Some(FontRequirement {
        key: chain_key(family, bold, italic),
        family: family.to_owned(),
        bold,
        italic,
        scripts,
        characters: Default::default(),
    })
}

/// The family layout measures a run with when it names none.
const DEFAULT_FAMILY: &str = "Calibri";

fn chain_key(family: &str, bold: bool, italic: bool) -> String {
    format!("{}|{}|{}", family.trim().to_lowercase(), u8::from(bold), u8::from(italic))
}

fn font_error(e: impl std::fmt::Display) -> CoreError {
    CoreError::BadFile(format!("Can't load a font for this document: {e}"))
}

/// The faces layout measures with and pages paint with: the document's embedded fonts first, then the bundled
/// faces the font manager resolves each requested family to. Layout and drawing share this one store, because the
/// display list names faces by their id in it.
struct Fonts {
    manager: FontManager,
    store: FontStore,
    /// Fallback chain per `family|bold|italic` key, first face first.
    chains: FontChains,
    /// How many embedded faces lead each chain.
    embedded: HashMap<String, usize>,
    /// Requests already resolved, by key and scripts.
    resolved: HashSet<(String, Vec<String>)>,
    /// A face measured as another family's metrics, by byte owner and family.
    views: HashMap<(FontId, String), FontId>,
    /// Faces that are a chain's own family rather than a fallback.
    own: HashSet<(String, FontId)>,
}

impl Fonts {
    fn new() -> Result<Self, CoreError> {
        Ok(Self {
            manager: FontManager::new(&FontSource::default(), FontLoading::OnDemand).map_err(font_error)?,
            store: FontStore::default(),
            chains: FontChains::new(),
            embedded: HashMap::new(),
            resolved: HashSet::new(),
            views: HashMap::new(),
            own: HashSet::new(),
        })
    }

    /// Puts the fonts embedded in the package at the head of their family's chain. A face that does not decode is
    /// skipped: the bundled faces stand in for it.
    fn register_embedded(&mut self, parts: &[(String, Vec<u8>)]) {
        let part = |path: &str| parts.iter().find(|(name, _)| name == path).map(|(_, bytes)| bytes.as_slice());
        let fonts = embedded_font_definitions(
            "word/fontTable.xml",
            part("word/fontTable.xml").unwrap_or_default(),
            part("word/_rels/fontTable.xml.rels").unwrap_or_default(),
            part,
        );
        for font in fonts {
            if font.family.trim().is_empty() {
                continue;
            }
            let Ok(id) = self.store.register_slice(&font.data) else {
                continue;
            };
            let key = chain_key(&font.family, font.bold, font.italic);
            self.own.insert((key.clone(), id));
            let embedded = self.embedded.entry(key.clone()).or_default();
            self.chains.entry(key).or_default().insert(*embedded, id);
            *embedded += 1;
        }
    }

    /// Loads the bundled faces each requirement needs, once per key and scripts.
    fn resolve(&mut self, requirements: &[FontRequirement]) -> Result<(), CoreError> {
        for request in requirements {
            let key = chain_key(&request.family, request.bold, request.italic);
            let resolved = (key.clone(), request.scripts.clone());
            if self.resolved.contains(&resolved) {
                continue;
            }
            let family = if request.family.trim().is_empty() { DEFAULT_FAMILY } else { request.family.as_str() };
            let (bold, italic) = (request.bold, request.italic);
            let (faces, glyph) =
                self.manager.resolve_with_glyph_fallback(family, bold, italic, &request.scripts, LastResortOffice::Word);
            let primary = self.manager.resolves_family_face(family, bold, italic);
            // With scripts asked for, faces outside the family's own resolution are script fallbacks: they go last.
            let own = (!request.scripts.is_empty())
                .then(|| self.manager.resolve(family, bold, italic, &[], LastResortOffice::Word));
            let mut deferred = None;
            let mut scripts = Vec::new();
            for (index, face) in faces.into_iter().enumerate() {
                let base = self.store.register_slice(&face.load().map_err(font_error)?).map_err(font_error)?;
                let script = own.as_ref().is_some_and(|own| {
                    !own.iter().any(|known| known.family == face.family && known.bold == face.bold && known.italic == face.italic)
                });
                if script {
                    scripts.push(base);
                    continue;
                }
                let id = self.measured_as(base, face.measure_as.as_deref().unwrap_or(family));
                if primary && index == 0 {
                    self.own.insert((key.clone(), id));
                }
                if glyph == Some(index) {
                    deferred = Some(id);
                } else {
                    self.append(&key, id);
                }
            }
            for id in deferred.into_iter().chain(scripts) {
                self.append(&key, id);
            }
            self.resolved.insert(resolved);
        }
        Ok(())
    }

    fn append(&mut self, key: &str, id: FontId) {
        let chain = self.chains.entry(key.to_owned()).or_default();
        if !chain.contains(&id) {
            chain.push(id);
        }
    }

    /// `base` measured as Word measures `family`; `base` itself when `family` has no metrics.
    fn measured_as(&mut self, base: FontId, family: &str) -> FontId {
        let owner = self.store.byte_owner(base).unwrap_or(base);
        *self
            .views
            .entry((owner, family.trim().to_lowercase()))
            .or_insert_with(|| self.store.register_named_substitute(base, family).unwrap_or(base))
    }

    /// Every chain as layout reads it, plus the face of the paragraph mark when the requirements name the default
    /// family and its chain starts with that family's own face.
    fn layout_chains(&self, requirements: &[FontRequirement]) -> BTreeMap<String, Vec<u32>> {
        let mut chains: BTreeMap<String, Vec<u32>> =
            self.chains.iter().map(|(key, ids)| (key.clone(), ids.iter().map(|id| id.to_u32()).collect())).collect();
        let key = chain_key(DEFAULT_FAMILY, false, false);
        let named = requirements.iter().any(|request| chain_key(&request.family, request.bold, request.italic) == key);
        if let Some(&head) = self.chains.get(&key).and_then(|chain| chain.first())
            && named
            && self.own.contains(&(key, head))
        {
            chains.insert(PARAGRAPH_MARK_FACE.to_owned(), vec![head.to_u32()]);
        }
        chains
    }
}

/// Markup Compatibility (`mc:`) namespace.
const MC: &str = "http://schemas.openxmlformats.org/markup-compatibility/2006";

/// The package as the engine can draw it: alternate content inside pictures resolved
/// ([`resolve_alternates_in_pictures`]) and pictures in encodings the engine can't decode re-encoded
/// ([`drawable_picture`]). The bytes as they are when nothing needs either.
fn drawable_package(bytes: &[u8]) -> Result<Cow<'_, [u8]>, CoreError> {
    let story = |path: &str| path.starts_with("word/") && path.ends_with(".xml");
    let wanted = |path: &str| story(path) || may_need_redrawing(path);
    let read = ooxml_opc::unzip_parts_where(bytes, u64::MAX, wanted).map_err(|e| bad("document", e))?;
    let mut replaced: HashMap<String, Vec<u8>> = read
        .into_iter()
        .filter_map(|(path, data)| {
            let drawable = if story(&path) {
                resolve_alternates_in_pictures(std::str::from_utf8(&data).ok()?)?.into_bytes()
            } else {
                drawable_picture(&data)?
            };
            Some((path, drawable))
        })
        .collect();
    if replaced.is_empty() {
        return Ok(Cow::Borrowed(bytes));
    }
    let mut parts = ooxml_opc::unzip_parts(bytes).map_err(|e| bad("document", e))?;
    for (path, data) in &mut parts {
        if let Some(drawable) = replaced.remove(path.as_str()) {
            *data = drawable;
        }
    }
    ooxml_opc::rezip_parts(&parts).map(Cow::Owned).map_err(|e| bad("document", e))
}

/// Whether the part at `path` is a picture [`drawable_picture`] may re-encode: a gzipped metafile or a TIFF.
fn may_need_redrawing(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    path.starts_with("word/") && [".emz", ".wmz", ".tif", ".tiff"].iter().any(|extension| path.ends_with(extension))
}

/// Largest picture [`drawable_picture`] writes; the engine refuses bigger pictures anyway.
const MAX_PICTURE_BYTES: u64 = 128 * 1024 * 1024;

/// TIFF compressions the engine decodes: none, CCITT, LZW, deflate and PackBits.
const ENGINE_TIFF_COMPRESSIONS: [u16; 8] = [1, 2, 3, 4, 5, 8, 32773, 32946];

/// A picture's bytes in a form the engine draws, or `None` when it draws them as they are or they don't decode.
/// The engine sniffs a picture's format from its bytes, so the part keeps its name. A gzipped metafile (.emz, .wmz)
/// is unzipped, and a TIFF in a compression the engine refuses (JPEG, which scanners write) becomes a PNG.
fn drawable_picture(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut metafile = Vec::new();
        flate2::read::GzDecoder::new(bytes).take(MAX_PICTURE_BYTES + 1).read_to_end(&mut metafile).ok()?;
        return (metafile.len() as u64 <= MAX_PICTURE_BYTES).then_some(metafile);
    }
    if tiff_compression(bytes).is_none_or(|compression| ENGINE_TIFF_COMPRESSIONS.contains(&compression)) {
        return None;
    }
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_PICTURE_BYTES);
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::Tiff);
    reader.limits(limits);
    let decoded = reader.decode().ok()?;
    let mut png = Vec::new();
    decoded.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png).ok()?;
    Some(png)
}

/// Whether the package holds EMF or WMF pictures (gzipped ones too), by part name; nothing is inflated.
fn has_metafiles(bytes: &[u8]) -> Result<bool, CoreError> {
    let found = std::cell::Cell::new(false);
    ooxml_opc::unzip_parts_where(bytes, 0, |path| {
        let path = path.to_ascii_lowercase();
        found.set(found.get() || [".emf", ".wmf", ".emz", ".wmz"].iter().any(|extension| path.ends_with(extension)));
        false
    })
    .map_err(|e| bad("document", e))?;
    Ok(found.get())
}

/// The faces metafile text names most, which the metafile player maps to the bundled metric-compatible faces.
/// A metafile's text draws only with faces already in the font store, and the store loads faces only as the
/// document's own text asks for them, so a caption in Times New Roman in a Calibri document drew nothing.
// Limit: a metafile naming another face draws its text in one of these; reading the faces its
// EMR_EXTCREATEFONTINDIRECTW records name and loading those lifts it.
const METAFILE_FAMILIES: [&str; 5] = ["Times New Roman", "Arial", "Courier New", "Calibri", "Cambria"];

fn metafile_requirements() -> Vec<FontRequirement> {
    METAFILE_FAMILIES
        .iter()
        .map(|family| FontRequirement {
            key: chain_key(family, false, false),
            family: (*family).to_owned(),
            bold: false,
            italic: false,
            scripts: Vec::new(),
            characters: Default::default(),
        })
        .collect()
}

/// The compression of a TIFF's first image (1, none, when it names none); `None` when `bytes` is no TIFF.
fn tiff_compression(bytes: &[u8]) -> Option<u16> {
    let little = match bytes.get(..4)? {
        b"II\x2a\x00" => true,
        b"MM\x00\x2a" => false,
        _ => return None,
    };
    let u16_at = |at: usize| {
        let pair = [*bytes.get(at)?, *bytes.get(at + 1)?];
        Some(if little { u16::from_le_bytes(pair) } else { u16::from_be_bytes(pair) })
    };
    let quad = bytes.get(4..8)?.try_into().ok()?;
    let directory = usize::try_from(if little { u32::from_le_bytes(quad) } else { u32::from_be_bytes(quad) }).ok()?;
    for entry in 0..usize::from(u16_at(directory)?) {
        let at = directory + 2 + entry * 12;
        if u16_at(at)? == 259 {
            return u16_at(at + 8);
        }
    }
    Some(1)
}

/// `xml` with its pictures' alternate content resolved, or `None` when it has none.
fn resolve_alternates_in_pictures(xml: &str) -> Option<String> {
    if !xml.contains("AlternateContent") {
        return None;
    }
    let mut output: Option<String> = None;
    for prefix in mc_prefixes(xml) {
        let source = output.as_deref().unwrap_or(xml);
        let name = format!("{prefix}:AlternateContent");
        let mut resolved = String::new();
        let (mut copied, mut at) = (0, 0);
        while let Some(start) = find_start_tag(source, at, &name) {
            let Some(end) = element_end(source, start, &name) else {
                break;
            };
            if inside_picture(&source[..start])
                && let Some(branch) = chosen_branch(&source[start..end], prefix)
            {
                resolved.push_str(&source[copied..start]);
                resolved.push_str(branch);
                copied = end;
            }
            at = end;
        }
        if copied > 0 {
            resolved.push_str(&source[copied..]);
            output = Some(resolved);
        }
    }
    output
}

/// The prefixes `xml` binds to the Markup Compatibility namespace.
fn mc_prefixes(xml: &str) -> Vec<&str> {
    let mut prefixes = Vec::new();
    for (at, _) in xml.match_indices(MC) {
        let Some(before) = xml[..at].strip_suffix(['"', '\'']).and_then(|before| before.strip_suffix('=')) else {
            continue;
        };
        let Some(declaration) = before.rfind("xmlns:") else {
            continue;
        };
        let prefix = &before[declaration + "xmlns:".len()..];
        if !prefix.is_empty() && prefix.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') && !prefixes.contains(&prefix) {
            prefixes.push(prefix);
        }
    }
    prefixes
}

/// Where the next start tag named exactly `name` begins, from `from` on.
fn find_start_tag(xml: &str, from: usize, name: &str) -> Option<usize> {
    let mut at = from;
    while let Some(found) = xml[at..].find(name) {
        let start = at + found;
        let tag = start.checked_sub(1).filter(|&open| xml.as_bytes().get(open) == Some(&b'<'));
        let after = xml.as_bytes().get(start + name.len());
        if let Some(open) = tag
            && matches!(after, Some(b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/'))
        {
            return Some(open);
        }
        at = start + name.len();
    }
    None
}

/// The end, past its end tag, of the `name` element whose start tag begins at `start`; same-name descendants nest.
fn element_end(xml: &str, start: usize, name: &str) -> Option<usize> {
    let close = format!("</{name}>");
    let mut depth = 0usize;
    let mut at = start;
    loop {
        let next_close = at + xml[at..].find(&close)?;
        match find_start_tag(xml, at, name).filter(|&open| open < next_close) {
            Some(open) => {
                let tag_end = open + xml[open..].find('>')?;
                at = tag_end + 1;
                if xml[..tag_end].ends_with('/') {
                    if depth == 0 {
                        return Some(at);
                    }
                } else {
                    depth += 1;
                }
            }
            None => {
                at = next_close + close.len();
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(at);
                }
            }
        }
    }
}

/// Whether the text before a point ends inside an open `pic:pic` element.
fn inside_picture(before: &str) -> bool {
    let mut at = before.len();
    while let Some(found) = before[..at].rfind("<pic:pic") {
        if matches!(before.as_bytes().get(found + "<pic:pic".len()), Some(b' ' | b'\t' | b'\r' | b'\n' | b'>')) {
            return before[found..].find("</pic:pic>").is_none();
        }
        at = found;
    }
    false
}

/// The content an alternate-content element stands for: its fallback's, else its first choice's.
fn chosen_branch<'a>(alternate: &'a str, prefix: &str) -> Option<&'a str> {
    ["Fallback", "Choice"].into_iter().find_map(|branch| {
        let name = format!("{prefix}:{branch}");
        let start = find_start_tag(alternate, 1, &name)?;
        let end = element_end(alternate, start, &name)?;
        let tag_end = start + alternate[start..].find('>')?;
        if alternate[..tag_end].ends_with('/') {
            return Some("");
        }
        alternate.get(tag_end + 1..end.checked_sub(name.len() + "</>".len())?)
    })
}

/// What the Word editor (`doc_edit.rs`) uses: the retained layout opened once, edits mirrored into its session,
/// and a relayout that measures again only the blocks those edits changed.
impl Words {
    pub(crate) fn open_retained(bytes: &[u8]) -> Result<Self, CoreError> {
        Self::open(bytes)
    }

    pub(crate) fn engine(&self) -> &EngineSession {
        &self.engine
    }

    pub(crate) fn page_total(&self) -> u32 {
        self.pages
    }

    /// PNG of page `index` at `scale`, or `None` past the last page.
    pub(crate) fn render_page(&self, index: u32, scale: f32) -> Result<Option<Vec<u8>>, CoreError> {
        Ok(self.draw(index, scale)?.map(|page| page.bytes))
    }

    /// The package fields the layout request reads, as JSON.
    pub(crate) fn layout_package_json(package: &docx_parse::S9PackageWire) -> Result<Value, CoreError> {
        layout_package(package).map_err(|e| bad("document", e))
    }

    /// Lays the session out again after edits made through [`Self::engine`]. The engine reuses the measurement of
    /// every block whose content and width did not change; faces a new font needs load first.
    pub(crate) fn relayout(&mut self, package: &Value) -> Result<(), CoreError> {
        let mut request = docx_edit::layout_request::region_layout_request(package, PAGE_GAP);
        request["measurement"] = docx_edit::layout_request::measurement(package);
        let requirements =
            self.engine.layout_font_requirements_json(&request.to_string()).map_err(|e| bad("document", e))?;
        let requirements = font_requirements(&requirements)?;
        let fonts = self.fonts.get_mut();
        fonts.resolve(&requirements)?;
        self.layout_chains = fonts.layout_chains(&requirements);
        request["measurement"]["fontChains"] = json!(self.layout_chains);
        let request = request.to_string();
        let engine = &self.engine;
        docx_layout::with_measure_font_store(&mut fonts.store, || {
            engine.layout_document_with_regions_after_edit(&request, None)
        })
        .map_err(|e| bad("document", e))?;
        self.pages = u32::try_from(self.engine.stats().retained_pages).map_err(|e| bad("document", e))?;
        // The page text caches describe the old layout.
        self.blocks = OnceCell::new();
        self.skipped.get_mut().clear();
        let pages = self.pages as usize;
        self.built.get_mut().retain(|&page| page < pages);
        self.build_display()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `test` on a thread with the engine's stack, as `OfficeDoc` does: layout recurses on nested content.
    fn on_engine_stack(test: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .stack_size(super::super::ENGINE_STACK)
            .spawn(test)
            .unwrap()
            .join()
            .unwrap();
    }

    /// Opens a fixture by its path under `tests/fixtures`.
    fn open(path: &str) -> Words {
        let path = format!("{}/tests/fixtures/{path}", env!("CARGO_MANIFEST_DIR"));
        Words::open(&std::fs::read(path).unwrap()).unwrap()
    }

    /// Where `needle` starts in `text`; fails with the whole text when it is missing.
    fn at(text: &str, needle: &str) -> usize {
        text.find(needle).unwrap_or_else(|| panic!("{needle:?} is missing from:\n{text}"))
    }

    /// Page `index`'s text, checked to hold the engine's body text unchanged, whole and in one piece.
    fn page_text_around_body(doc: &Words, index: u32) -> (String, String) {
        let text = doc.page_text(index).unwrap().unwrap();
        let body = doc.body_text(index).unwrap();
        assert!(text.contains(&body), "page {index} lost its body text {body:?}:\n{text}");
        (text, body)
    }

    // Bug51170.docx: Apache POI test-data (Apache License 2.0).
    #[test]
    fn bug51170_lays_out_once_and_draws_its_header_picture() {
        on_engine_stack(|| {
            let doc = open("docx/Bug51170.docx");
            assert_eq!(doc.page_count(), Some(7));
            let first = doc.page_text(0).unwrap().unwrap();
            assert!(first.contains("CONSELHO NACIONAL DA INDUSTRIA DO GOLFE"), "{first}");
            assert!(doc.page_text(7).unwrap().is_none());

            let laid_out = doc.engine.stats();
            for page in [6, 0, 3] {
                assert!(doc.render(page, 1.5).unwrap().unwrap().starts_with(b"\x89PNG"));
            }
            assert!(doc.render(7, 1.0).unwrap().is_none());
            let drawn = doc.engine.stats();
            assert_eq!(drawn.pagination_calls, laid_out.pagination_calls, "drawing pages laid the document out again");
            assert_eq!(drawn.layout_epoch, laid_out.layout_epoch, "drawing pages laid the document out again");
            // The display list is converted once; drawing a page builds that page alone.
            assert_eq!(drawn.display_builds, laid_out.display_builds, "drawing pages converted the whole layout again");

            // Page 2 carries the header logo: a PDF choice with a PNG fallback inside the picture.
            let header = doc.with_page(1, |list| Ok(serde_json::to_string(&list.pages[1].header).unwrap())).unwrap();
            assert!(header.contains("data:image/png"), "the header picture has no PNG source");
            let second = doc.draw(1, 1.0).unwrap().unwrap();
            assert_eq!(second.skipped_images, 0, "{:?}", second.skipped_pictures);
        });
    }

    // WordWithAttachments.docx: Apache POI test-data (Apache License 2.0). Its embedded objects show EMF and WMF previews.
    #[test]
    fn word_with_attachments_draws_both_pages_and_their_metafiles() {
        on_engine_stack(|| {
            let doc = open("docx/WordWithAttachments.docx");
            assert_eq!(doc.page_count(), Some(2));
            let first = doc.page_text(0).unwrap().unwrap();
            assert!(first.contains("Русский вариант"), "{first}");
            let laid_out = doc.engine.stats().pagination_calls;
            for page in [1, 0] {
                let drawn = doc.draw(page, 1.0).unwrap().unwrap();
                assert_eq!(drawn.skipped_images, 0, "page {page}: {:?}", drawn.skipped_pictures);
            }
            assert_eq!(doc.engine.stats().pagination_calls, laid_out);
        });
    }

    #[test]
    fn picture_alternate_content_resolves_to_its_fallback() {
        let xml = concat!(
            r#"<w:hdr xmlns:ve="http://schemas.openxmlformats.org/markup-compatibility/2006"><w:p><w:r><w:drawing><pic:pic>"#,
            r#"<pic:nvPicPr/><ve:AlternateContent><ve:Choice Requires="ma"><pic:blipFill><a:blip r:embed="rId1"/></pic:blipFill></ve:Choice>"#,
            r#"<ve:Fallback><pic:blipFill><a:blip r:embed="rId2"/></pic:blipFill></ve:Fallback></ve:AlternateContent><pic:spPr/>"#,
            r#"</pic:pic></w:drawing></w:r></w:p></w:hdr>"#,
        );
        let resolved = resolve_alternates_in_pictures(xml).unwrap();
        assert!(resolved.contains(r#"<pic:nvPicPr/><pic:blipFill><a:blip r:embed="rId2"/></pic:blipFill><pic:spPr/>"#), "{resolved}");

        // Alternate content around a whole drawing is the engine's to resolve.
        let run = r#"<w:r xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006"><mc:AlternateContent><mc:Choice Requires="wps"><w:drawing/></mc:Choice><mc:Fallback><w:pict/></mc:Fallback></mc:AlternateContent></w:r>"#;
        assert_eq!(resolve_alternates_in_pictures(run), None);
    }

    // DiffFirstPageHeadFoot.docx: Apache POI test-data (Apache License 2.0). Its first page has its own header and
    // footer; the second page's spread over three tab stops.
    #[test]
    fn headers_and_footers_read_on_their_own_pages_around_the_body() {
        on_engine_stack(|| {
            let doc = open("wordtext/DiffFirstPageHeadFoot.docx");
            assert_eq!(doc.page_count(), Some(2));
            let laid_out = doc.engine.stats();

            let (first, body) = page_text_around_body(&doc, 0);
            assert!(body.contains("This is a sample word document."), "{body}");
            assert!(!body.contains("I am the header"), "the engine's body text now reads the header:\n{body}");
            let header = at(&first, "I am the header on the first page, and I’m nice and simple");
            let footer = at(&first, "The footer of the first page");
            assert!(header < at(&first, &body) && at(&first, &body) < footer, "{first}");
            assert!(!first.contains("Mid header") && !first.contains("Footer Middle"), "{first}");

            let (second, body) = page_text_around_body(&doc, 1);
            assert!(body.contains("This is page two"), "{body}");
            let header = at(&second, "First header column!");
            assert!(header < at(&second, "Mid header") && at(&second, "Mid header") < at(&second, "Right header!"));
            let footer = at(&second, "Footer Left");
            assert!(header < at(&second, &body) && at(&second, &body) < footer, "{second}");
            assert!(second.ends_with("Footer Right"), "{second}");
            assert!(!second.contains("first page"), "{second}");

            let read = doc.engine.stats();
            assert_eq!(read.pagination_calls, laid_out.pagination_calls, "reading text laid the document out again");
            assert_eq!(read.layout_epoch, laid_out.layout_epoch, "reading text laid the document out again");
        });
    }

    // footnotes.docx: Apache POI test-data (Apache License 2.0).
    #[test]
    fn a_footnote_reads_after_the_body_of_its_page() {
        on_engine_stack(|| {
            let doc = open("wordtext/footnotes.docx");
            let (text, body) = page_text_around_body(&doc, 0);
            // The engine's body text keeps the footnote's reference mark.
            assert!(body.contains("Eto ochen prostoy1 text so snoskoy"), "{body}");
            assert!(!body.contains("snoska"), "{body}");
            assert!(at(&text, &body) < at(&text, "snoska"), "{text}");
        });
    }

    // endnotes.docx: Apache POI test-data (Apache License 2.0).
    #[test]
    fn an_endnote_reads_on_the_last_page_only() {
        on_engine_stack(|| {
            let doc = open("wordtext/endnotes.docx");
            let last = doc.page_count().unwrap() - 1;
            for page in 0..last {
                let (text, _) = page_text_around_body(&doc, page);
                assert!(!text.contains("XXX"), "page {page} reads the endnote:\n{text}");
            }
            let (text, body) = page_text_around_body(&doc, last);
            assert!(!body.contains("XXX"), "{body}");
            assert!(at(&text, &body) < at(&text, "XXX"), "{text}");
        });
    }

    // shapes-with-text.docx: Apache POI test-data (Apache License 2.0). A text box, a rectangle and an ellipse with
    // text, and a group whose shapes hold text, each anchored to an empty paragraph and saved with VML fallbacks.
    #[test]
    fn text_boxes_and_shapes_read_once_each_from_the_top() {
        on_engine_stack(|| {
            let doc = open("wordtext/shapes-with-text.docx");
            let text = doc.page_text(0).unwrap().unwrap();
            let boxes = [
                "Floating text box",
                "An ellipse with text inside",
                "A square shape with text inside",
                "A group of shapes",
                "Where some contain text",
            ];
            for text_box in boxes {
                assert_eq!(text.matches(text_box).count(), 1, "{text_box:?} does not read once:\n{text}");
            }
            let starts: Vec<usize> = boxes[..4].iter().map(|text_box| at(&text, text_box)).collect();
            assert!(starts.is_sorted(), "boxes out of position order:\n{text}");
        });
    }

    // WordWithAttachments.docx: Apache POI test-data (Apache License 2.0). A VML text box sits beside the first page's
    // body text.
    #[test]
    fn a_vml_text_box_reads_after_the_body_of_its_page() {
        on_engine_stack(|| {
            let doc = open("docx/WordWithAttachments.docx");
            let (text, body) = page_text_around_body(&doc, 0);
            assert!(body.contains("Русский вариант"), "{body}");
            assert!(!body.contains("Словарь"), "{body}");
            let text_box = at(&text, "Словарь");
            assert!(at(&text, &body) < text_box, "{text}");
            assert!(text_box < at(&text, "dictionary") && at(&text, "dictionary") < at(&text, "Луғат"), "{text}");
        });
    }

    /// What the display-list conversion could not read on `page`, for failure messages.
    fn unreadable(doc: &Words, page: usize) -> Vec<String> {
        let (_, unreadable) = doc.engine.retained_page_display_list(&BTreeMap::new(), page).unwrap();
        unreadable.iter().map(|entry| format!("{} on {:?}: {}", entry.block, entry.page, entry.reason)).collect()
    }

    // drawing.docx: Apache POI test-data (Apache License 2.0); betteroffice-demo.docx: the betteroffice-docx 0.6.0 test
    // corpus (Apache-2.0).
    #[test]
    fn fixture_pages_convert_whole() {
        on_engine_stack(|| {
            for path in [
                "docx/Bug51170.docx",
                "docx/WordWithAttachments.docx",
                "doc_edit/betteroffice-demo.docx",
                "wordtext/DiffFirstPageHeadFoot.docx",
                "wordtext/drawing.docx",
                "wordtext/shapes-with-text.docx",
            ] {
                let doc = open(path);
                for page in 0..doc.page_count().unwrap() {
                    let skipped = doc.skipped_on_page(page).unwrap();
                    assert_eq!(skipped, 0, "{path} page {page}: {:?}", unreadable(&doc, page as usize));
                }
                assert_eq!(doc.skipped_on_page(doc.pages).unwrap(), 0);
            }
        });
    }

    #[test]
    fn skipped_blocks_count_once_on_the_pages_that_place_them() {
        let blocks = PageBlocks { body: HashSet::new(), all: ["p1", "t2"].map(String::from).into() };
        let entry = |block: &str, page| UnreadableDisplayInput { block: block.into(), page, reason: String::new() };
        let unreadable = [
            // A block it could not read at all, placed on the page.
            entry("t2", None),
            // The same block's fragment on the page counts with it.
            entry("t2", Some(3)),
            // Fragments left off this page and another.
            entry("p9", Some(3)),
            entry("p1", Some(4)),
            // A block placed elsewhere.
            entry("s5", None),
        ];
        assert_eq!(unreadable_on(Some(&blocks), 3, &unreadable), 2);
        assert_eq!(unreadable_on(None, 4, &unreadable), 1);
        assert_eq!(unreadable_on(Some(&blocks), 5, &unreadable), 1);
    }

    #[test]
    fn paragraph_pieces_join_as_the_page_shows_them() {
        let piece = |text, paragraph: &str, left: f64, right: f64, baseline: f64| Piece {
            text,
            paragraph: Some(paragraph.to_owned()),
            left,
            right,
            baseline,
        };
        let pieces = [
            piece("Left", "a", 0.0, 30.0, 10.0),
            piece("Middle", "a", 100.0, 150.0, 10.0),
            piece("Right", "a", 150.0, 190.0, 10.0),
            piece("wrapped", "a", 0.0, 50.0, 25.0),
            piece("Next ", "b", 0.0, 40.0, 40.0),
            piece("line", "b", 0.0, 30.0, 55.0),
            piece("  ", "c", 0.0, 10.0, 70.0),
        ];
        assert_eq!(paragraph_texts(pieces), ["Left\tMiddleRight wrapped", "Next line"]);
    }

    /// A .docx of `paragraphs` body paragraphs of plain text, one style, no parts beyond the main document.
    fn long_docx(paragraphs: usize) -> Vec<u8> {
        use std::io::Write;
        let mut body = String::new();
        for index in 0..paragraphs {
            body.push_str(&format!(
                "<w:p><w:r><w:t>Paragraph {index}. The quick brown fox jumps over the lazy dog while the long document \
                 keeps on going, line after line, so that it fills many pages.</w:t></w:r></w:p>"
            ));
        }
        let document = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>{body}<w:sectPr><w:pgSz w:w="12240" w:h="15840"/><w:pgMar w:top="1440" w:right="1440" w:bottom="1440" w:left="1440" w:header="720" w:footer="720" w:gutter="0"/></w:sectPr></w:body></w:document>"#
        );
        let parts = [
            (
                "[Content_Types].xml",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#.to_owned(),
            ),
            (
                "_rels/.rels",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#.to_owned(),
            ),
            ("word/document.xml", document),
        ];
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, xml) in parts {
            zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(xml.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    /// Timings of opening a long document and drawing its pages, against the per-call conversion of the whole
    /// layout that drawing used before the engine kept its display list. Run with
    /// `cargo test --release --lib long_document_timings -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn long_document_timings() {
        on_engine_stack(|| {
            let bytes = long_docx(3000);
            let time = |what: &str, run: &mut dyn FnMut()| {
                let start = std::time::Instant::now();
                run();
                eprintln!("{what}: {:?}", start.elapsed());
            };
            let mut doc = None;
            time("open", &mut || doc = Some(Words::open(&bytes).unwrap()));
            let doc = doc.unwrap();
            let last = doc.page_count().unwrap() - 1;
            eprintln!("pages: {}", last + 1);
            // The page drawn from a display list converted anew for the call, as before.
            let convert_and_draw = |page: usize| {
                let mut fonts = doc.fonts.borrow_mut();
                let (list, _) = docx_layout::with_measure_font_store(&mut fonts.store, || {
                    doc.engine.retained_page_display_list(&doc.layout_chains, page)
                })
                .unwrap();
                fonts.resolve(&display_requirements(&list, page)).unwrap();
                let mut caches = doc.caches.borrow_mut();
                let (glyphs, images) = &mut *caches;
                let supplied = ImageMap::new();
                let resources = RenderResources::new(&fonts.store, &fonts.chains, &supplied);
                docx_raster::render_page_cached_scaled(&list, page, &resources, glyphs, images, 1.0).unwrap();
            };
            let last_page = last as usize;
            time("before: render page 1", &mut || convert_and_draw(0));
            time("before: render last page", &mut || convert_and_draw(last_page));
            time("before: render page 1 again", &mut || convert_and_draw(0));
            time("after: render page 1", &mut || assert!(doc.render(0, 1.0).unwrap().is_some()));
            time("after: render page 2", &mut || assert!(doc.render(1, 1.0).unwrap().is_some()));
            time("after: render last page", &mut || assert!(doc.render(last, 1.0).unwrap().is_some()));
            time("after: render page 1 again", &mut || assert!(doc.render(0, 1.0).unwrap().is_some()));
            time("after: text of last page", &mut || assert!(doc.page_text(last).unwrap().is_some()));
            time("after: text of page 2", &mut || assert!(doc.page_text(1).unwrap().is_some()));
            time("after: text of every page", &mut || {
                for page in 0..=last {
                    assert!(doc.page_text(page).unwrap().is_some());
                }
            });
            time("before: text conversion of every page", &mut || {
                for page in 0..=last_page {
                    doc.engine.retained_page_display_list(&BTreeMap::new(), page).unwrap();
                }
            });
        });
    }

    // picture-kinds.docx: made for this test; one picture a page, each page opening with `kind:<name>`. Every
    // picture is a red half and a blue half, EMF ones too (rectangles in `emf.emf`, a bitmap in `emz.emz`), but for
    // the WMF pictures, WordWithAttachments.docx's icon, and the 1-bit TIFF.
    #[test]
    fn every_picture_kind_draws_but_a_link_to_a_missing_file() {
        on_engine_stack(|| {
            let doc = open("docx/picture-kinds.docx");
            let mut kinds = Vec::new();
            let mut failures = Vec::new();
            for page in 0..doc.page_count().unwrap() {
                let text = doc.page_text(page).unwrap().unwrap();
                let kind = text.lines().find_map(|line| line.strip_prefix("kind:")).unwrap().to_owned();
                let drawn = doc.draw(page, 1.0).unwrap().unwrap();
                let reasons: Vec<_> = drawn.skipped_pictures.iter().map(|skipped| skipped.reason.as_str()).collect();
                // Limit: a link to a file outside the document has no bytes to draw (see `Words::draw`).
                let expected: &[&str] = if kind == "linked_only" { &["missing"] } else { &[] };
                if reasons != expected {
                    failures.push(format!("{kind} on page {page} skipped {reasons:?}"));
                }
                // A picture must show both its colors, not a grey box or nothing.
                if !["linked_only", "tif_g4", "wmf", "wmz"].contains(&kind.as_str()) {
                    let image = image::load_from_memory(&drawn.bytes).unwrap().into_rgb8();
                    let red = image.pixels().filter(|p| p[0] > 200 && p[1] < 60 && p[2] < 60).count();
                    let blue = image.pixels().filter(|p| p[2] > 200 && p[0] < 60 && p[1] < 60).count();
                    if red < 1000 || blue < 1000 {
                        failures.push(format!("{kind} on page {page} drew red {red}, blue {blue}"));
                    }
                }
                kinds.push(kind);
            }
            assert!(failures.is_empty(), "{failures:#?}");
            assert_eq!(kinds.len(), 32, "{kinds:?}");
        });
    }

    // emf-text.docx: made for this test; its one picture is WordWithAttachments.docx's image2.emf, an icon caption
    // drawn only with text records (EMR_EXTTEXTOUTW in Times New Roman) in a document whose own text loads no serif face.
    #[test]
    fn a_text_only_emf_paints_its_text() {
        on_engine_stack(|| {
            let doc = open("docx/emf-text.docx");
            let drawn = doc.draw(0, 1.0).unwrap().unwrap();
            assert_eq!(drawn.skipped_images, 0, "{:?}", drawn.skipped_pictures);
            let image = image::load_from_memory(&drawn.bytes).unwrap().into_rgb8();
            let ink = image.pixels().filter(|p| p.0.iter().any(|&channel| channel < 128)).count();
            assert!(ink > 200, "the caption painted {ink} dark pixels");
        });
    }
}
