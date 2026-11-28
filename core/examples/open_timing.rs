//! Times each stage of opening an office file the way the app does.
//!
//! `cargo run --release --example open_timing -- <file>...`
//!
//! Documents and presentations go through `OfficeDoc` (the paged viewer), spreadsheets through `SheetDoc` (the cell
//! grid). Each stage runs on the bytes the previous stage made, then the whole open runs once more in the same
//! process to show what a second file pays.

use std::path::Path;
use std::time::{Duration, Instant};

use papercraft_core::{OfficeDoc, OfficeFamily, SheetDoc, to_ooxml};

/// The paged viewer's first page width: a 1080 px wide phone less 12 dp padding a side at 2.625 density.
const FIRST_WIDTH_PX: f32 = 1017.0;
/// `OfficePages` guesses a page 800 px wide at scale 1 until the first page tells it better.
const GUESSED_NATURAL_WIDTH: f32 = 800.0;

fn main() {
    let files: Vec<String> = std::env::args().skip(1).collect();
    if files.is_empty() {
        eprintln!("usage: open_timing <file>...");
        std::process::exit(2);
    }
    // The engine split below calls the engine on this thread; give it the stack `OfficeDoc`'s engine thread has.
    let run = move || {
        for file in files {
            if let Err(e) = time_file(Path::new(&file)) {
                println!("{file}: {e}");
            }
            println!();
        }
    };
    std::thread::Builder::new().stack_size(32 * 1024 * 1024).spawn(run).unwrap().join().unwrap();
}

fn family(path: &Path) -> Option<OfficeFamily> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "doc" | "docx" | "docm" | "dot" | "dotx" | "dotm" | "wps" | "wpt" => OfficeFamily::Document,
        "ppt" | "pptx" | "pptm" | "pot" | "potx" | "potm" | "pps" | "ppsx" | "ppsm" | "dps" | "dpt" => OfficeFamily::Presentation,
        "xls" | "xlsx" | "xlsm" | "xlt" | "xltx" | "xltm" | "xla" | "xlam" | "et" | "ett" => OfficeFamily::Spreadsheet,
        _ => return None,
    })
}

fn timed<T>(label: &str, f: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let out = f();
    row(label, start.elapsed());
    out
}

fn row(label: &str, took: Duration) {
    println!("  {label:<28} {:>9.1} ms", took.as_secs_f64() * 1000.0);
}

fn time_file(path: &Path) -> Result<(), String> {
    let family = family(path).ok_or("not an office file")?;
    println!("{}", path.display());
    let total = Instant::now();
    let bytes = timed("read", || std::fs::read(path)).map_err(|e| e.to_string())?;
    let legacy = !bytes.starts_with(b"PK");
    match family {
        OfficeFamily::Spreadsheet => time_sheet(&bytes, legacy)?,
        _ => time_pages(&bytes, family, legacy)?,
    }
    row("total", total.elapsed());
    // A second open in the same process: what one-time work (fonts, tables) the first one paid.
    let again = Instant::now();
    match family {
        OfficeFamily::Spreadsheet => {
            let doc = SheetDoc::open(bytes, family, None).map_err(|e| e.to_string())?;
            first_window(&doc)?;
        }
        _ => {
            let doc = OfficeDoc::open(bytes, family).map_err(|e| e.to_string())?;
            doc.render_page(0, FIRST_WIDTH_PX / GUESSED_NATURAL_WIDTH).map_err(|e| e.to_string())?;
        }
    }
    row("2nd open + first page", again.elapsed());
    Ok(())
}

fn time_pages(bytes: &[u8], family: OfficeFamily, legacy: bool) -> Result<(), String> {
    let ooxml = if legacy {
        timed("convert", || to_ooxml(bytes.to_vec(), family)).map_err(|e| e.to_string())?
    } else {
        bytes.to_vec()
    };
    let doc = timed("open (parse + count)", || OfficeDoc::open(ooxml, family)).map_err(|e| e.to_string())?;
    let count = timed("page count", || doc.page_count());
    // `OfficePages` sizes the first page from the core's page width when it has one, else from a guess.
    let scale = FIRST_WIDTH_PX / doc.page_width().unwrap_or(GUESSED_NATURAL_WIDTH);
    let png = timed("first page", || doc.render_page(0, scale)).map_err(|e| e.to_string())?.unwrap_or_default();
    let (w, h) = png_size(&png);
    timed("first page again", || doc.render_page(0, scale)).map_err(|e| e.to_string())?;
    if count.is_none_or(|n| n > 1) {
        let natural = if w > 0 { w as f32 / scale } else { GUESSED_NATURAL_WIDTH };
        timed("second page", || doc.render_page(1, FIRST_WIDTH_PX / natural)).map_err(|e| e.to_string())?;
    }
    println!("  pages {count:?}, first page {w}x{h} px, {} KB PNG", png.len() / 1024);
    if matches!(family, OfficeFamily::Presentation) {
        engine_split(&ooxml_again(bytes, family, legacy)?, scale)?;
    }
    Ok(())
}

fn ooxml_again(bytes: &[u8], family: OfficeFamily, legacy: bool) -> Result<Vec<u8>, String> {
    if legacy { to_ooxml(bytes.to_vec(), family).map_err(|e| e.to_string()) } else { Ok(bytes.to_vec()) }
}

/// The presentation engine's own stages, called directly, inside `open` and `first page` above.
fn engine_split(pptx: &[u8], scale: f32) -> Result<(), String> {
    use betteroffice_pptx::{PngTarget, Presentation, RenderOptions};
    println!("  engine:");
    let deck = timed("  Presentation::open", || Presentation::open(pptx)).map_err(|e| e.to_string())?;
    timed("  layout slide 0", || deck.render_slide(0)).map_err(|e| e.to_string())?;
    let options = RenderOptions { scale, ..Default::default() };
    timed("  layout + raster + PNG", || deck.render_png(PngTarget { slide: 0 }, &options)).map_err(|e| e.to_string())?;
    Ok(())
}

fn time_sheet(bytes: &[u8], legacy: bool) -> Result<(), String> {
    if legacy {
        // `SheetDoc::open` converts again below; this row shows the conversion's share of it.
        timed("convert (inside open)", || to_ooxml(bytes.to_vec(), OfficeFamily::Spreadsheet)).map_err(|e| e.to_string())?;
    }
    let doc = timed("open (unpack + active sheet)", || SheetDoc::open(bytes.to_vec(), OfficeFamily::Spreadsheet, None))
        .map_err(|e| e.to_string())?;
    let count = timed("page count", || doc.sheets().len());
    let cells = timed("first screen of cells", || first_window(&doc))?;
    println!("  sheets {count}, {cells} cells on the first screen");
    Ok(())
}

/// What the grid asks for before it draws: the active sheet's layout, sizes, merges and its first screen of cells.
fn first_window(doc: &SheetDoc) -> Result<usize, String> {
    let sheet = doc.active_sheet();
    let e = |e: papercraft_core::CoreError| e.to_string();
    doc.layout(sheet).map_err(e)?;
    doc.col_widths(sheet).map_err(e)?;
    doc.row_heights(sheet).map_err(e)?;
    doc.merges(sheet).map_err(e)?;
    Ok(doc.cells(sheet, 0, 60, 0, 20).map_err(e)?.len())
}

fn png_size(png: &[u8]) -> (u32, u32) {
    if png.len() < 24 {
        return (0, 0);
    }
    let be = |at: usize| u32::from_be_bytes([png[at], png[at + 1], png[at + 2], png[at + 3]]);
    (be(16), be(20))
}
