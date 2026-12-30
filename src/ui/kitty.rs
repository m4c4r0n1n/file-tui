use std::io::Write;

use ratatui::{
    buffer::{Buffer, CellDiffOption},
    layout::Rect,
    style::Color,
};

/// Delete Kitty graphics placements that intersect the top-left cell of each
/// rect (placements are anchored there, so one point per image suffices).
/// Only z=0 ones: underlays (ui::underlay) beneath that cell must survive.
/// Coordinates are 1-based cells per the kitty graphics protocol.
pub fn delete_at(out: &mut impl Write, rects: &[Rect]) -> std::io::Result<()> {
    for r in rects {
        write!(out, "\x1b_Ga=d,d=q,x={},y={},z=0\x1b\\", r.x + 1, r.y + 1)?;
    }
    out.flush()
}

/// The image id in a transmission (`\x1b_G...,i=123,...`).
#[cfg(test)]
pub fn image_id(transmit: &str) -> Option<u32> {
    let start = transmit.find("\x1b_G")? + 3;
    let keys = &transmit[start..transmit[start..].find(';').map_or(transmit.len(), |e| start + e)];
    keys.split(',').find_map(|kv| kv.strip_prefix("i=")?.parse().ok())
}

/// Free images' data in kitty (uppercase `I`: placements and stored data).
/// Placeholder images keep their data until freed; never freeing them
/// fills kitty's 320 MB quota, and then kitty drops older images, which may
/// still be on screen.
pub fn free_images(out: &mut impl Write, ids: &[u32]) -> std::io::Result<()> {
    for id in ids {
        write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\")?;
    }
    Ok(())
}

/// Delete every visible placement (bulk changes: navigation, view switch, resize).
/// Kitty text sizing protocol (OSC 66): write `text` at normal size,
/// vertically centered in a block `rows` tall, at cell (`x`, `y`). Returns
/// the escape sequence (cursor move, colors, text) and the columns used;
/// the caller marks those cells as skipped so ratatui leaves them alone.
/// Each block holds at most 7*rows columns, so long text is chunked.
pub fn centered_text(
    x: u16, y: u16, rows: u16, max_w: u16, text: &str,
    fg: (u8, u8, u8), bg: Option<(u8, u8, u8)>,
) -> (String, u16) {
    use std::fmt::Write;
    let rows = rows.clamp(1, 7);
    let row = y + (rows - 1) / 2;
    let mut out = format!("\x1b[{};{}H\x1b[38;2;{};{};{}m", row + 1, x + 1, fg.0, fg.1, fg.2);
    match bg {
        Some((r, g, b)) => { let _ = write!(out, "\x1b[48;2;{r};{g};{b}m"); }
        None => out.push_str("\x1b[49m"),
    }
    let chars: Vec<char> = text.chars().filter(|c| !c.is_control()).collect();
    let n = chars.len().min(max_w as usize);
    out.extend(chars[..n].iter());
    out.push_str("\x1b[0m");
    (out, n as u16)
}

/// Columns `centered_text` needs for `chars` characters at `rows` tall
/// (each chunk keeps a spare column).
pub fn centered_width(chars: usize, rows: u16) -> u16 {
    let rows = rows.clamp(1, 7);
    let per = (7 * rows - 1) as usize;
    let (full, rest) = (chars / per, chars % per);
    let last = if rest == 0 { 0 } else { (rest as u16 + 1).div_ceil(rows) * rows };
    full as u16 * 7 * rows + last
}

/// An image kitty shows through unicode placeholders: its id, and the
/// message that gives kitty the pixels, until that's been sent.
pub struct Staged {
    pub id: u32,
    /// Bytes of pixels kitty holds for it.
    pub bytes: usize,
    transmit: Option<String>,
    /// The shared memory the pixels wait in until kitty takes them.
    shm: Option<std::path::PathBuf>,
}

impl Drop for Staged {
    fn drop(&mut self) {
        // Never sent: kitty won't be removing the pixels, so we do
        if self.transmit.is_some() && let Some(shm) = &self.shm {
            let _ = std::fs::remove_file(shm);
        }
    }
}

/// Whether kitty takes pixels from shared memory: it said so at startup
/// (see `probe_shared_memory`).
static SHARES_MEMORY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Ask kitty whether it can read an image we leave in shared memory. It
/// can't over ssh or from inside a container, and other terminals speaking
/// its protocol may not at all; only a yes turns it on.
/// FILE_TUI_NO_SHM=1 keeps it off. Call in raw mode, before
/// events are read.
pub fn probe_shared_memory() {
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use std::os::fd::AsFd;
    if std::env::var_os("FILE_TUI_NO_SHM").is_some_and(|v| !v.is_empty()) {
        return;
    }
    let name = format!("{SHM_PREFIX}{}-probe", std::process::id());
    let path = std::path::Path::new(SHM_DIR).join(&name);
    if std::fs::write(&path, [0u8; 4]).is_err() {
        return;
    }
    let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, format!("/{name}"));
    // The device attributes answer comes last, from any terminal
    let mut out = std::io::stdout();
    let asked = write!(out, "\x1b_Gi=31,a=q,t=s,f=32,s=1,v=1;{b64}\x1b\\\x1b[c").and_then(|_| out.flush());
    let mut answer = Vec::new();
    let stdin = std::io::stdin();
    let until = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while asked.is_ok() && std::time::Instant::now() < until {
        let mut fds = [PollFd::new(stdin.as_fd(), PollFlags::POLLIN)];
        if !matches!(poll(&mut fds, PollTimeout::from(50u8)), Ok(n) if n > 0) {
            continue;
        }
        let mut buf = [0u8; 256];
        match nix::unistd::read(stdin.as_fd(), &mut buf) {
            Ok(n) if n > 0 => answer.extend_from_slice(&buf[..n]),
            _ => break,
        }
        let attrs = answer.windows(3).position(|w| w == b"\x1b[?");
        if attrs.is_some_and(|at| answer[at..].contains(&b'c')) {
            break;
        }
    }
    let _ = std::fs::remove_file(&path);
    let ok = answer.windows(9).any(|w| w == b"Gi=31;OK\x1b");
    SHARES_MEMORY.store(ok, std::sync::atomic::Ordering::Relaxed);
    tracing::info!("images go to kitty {}", if ok { "through shared memory" } else { "as text" });
}

fn shares_memory() -> bool {
    SHARES_MEMORY.load(std::sync::atomic::Ordering::Relaxed)
}

const SHM_DIR: &str = "/dev/shm";
const SHM_PREFIX: &str = "file-tui-";

/// Remove pixels left in shared memory by instances that are gone (one
/// that crashed between writing an image and kitty taking it).
pub fn clean_stale_shm() {
    let Ok(dir) = std::fs::read_dir(SHM_DIR) else { return; };
    for entry in dir.flatten() {
        let name = entry.file_name();
        let Some(rest) = name.to_str().and_then(|n| n.strip_prefix(SHM_PREFIX)) else { continue; };
        let pid = rest.split('-').next().unwrap_or_default();
        if !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) && !std::path::Path::new("/proc").join(pid).exists() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Get an image ready for kitty: an id, and the message handing over its
/// pixels. The pixels go into shared memory for kitty to pick up (it
/// removes them once read), so the message is a few dozen bytes; as text
/// through the terminal, an icon-sized picture is about 180 KB, a row of
/// them most of a megabyte that both ends stall on while scrolling. Where
/// kitty can't see our shared memory they go as text, as before.
pub fn stage(img: &image::RgbaImage) -> Staged {
    use std::fmt::Write as _;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicU32, Ordering};
    // Ids of our own, clear of the underlays' and the sidebar's (0x00F...)
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let id = 0x5A00_0000 | (n % 0x00FF_FFFF + 1);
    let (w, h) = (img.width(), img.height());
    let pixels = img.as_raw();
    let head = format!("\x1b_Gq=2,i={id},a=T,U=1,f=32,s={w},v={h}");

    if shares_memory() {
        let name = format!("{SHM_PREFIX}{}-{n}", std::process::id());
        let path = std::path::Path::new(SHM_DIR).join(&name);
        let written = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)
            .and_then(|mut f| f.write_all(pixels));
        match written {
            Ok(()) => {
                let name = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, format!("/{name}"));
                return Staged { id, bytes: pixels.len(), transmit: Some(format!("{head},t=s;{name}\x1b\\")), shm: Some(path) };
            }
            Err(e) => {
                tracing::warn!("shared memory {}: {e}", path.display());
                let _ = std::fs::remove_file(&path);
            }
        }
    }

    let mut out = String::with_capacity(pixels.len() / 3 * 4 + pixels.len() / 3072 * 16 + 64);
    let chunks = pixels.chunks(3072);
    let last = chunks.len().saturating_sub(1);
    for (i, chunk) in chunks.enumerate() {
        let more = u8::from(i < last);
        if i == 0 {
            let _ = write!(out, "{head},t=d,m={more};");
        } else {
            let _ = write!(out, "\x1b_Gq=2,m={more};");
        }
        base64::Engine::encode_string(&base64::engine::general_purpose::STANDARD, chunk, &mut out);
        out.push_str("\x1b\\");
    }
    Staged { id, bytes: pixels.len(), transmit: Some(out), shm: None }
}

impl Staged {
    /// Fill `rect` with the image's placeholder cells. Returns the message
    /// to send kitty first, the first time.
    pub fn render(&mut self, rect: Rect, buf: &mut Buffer) -> Option<String> {
        let [extra, r, g, b] = self.id.to_be_bytes();
        let extra = DIACRITICS[extra as usize];
        for dy in 0..rect.height.min(DIACRITICS.len() as u16) {
            let row = DIACRITICS[dy as usize];
            for dx in 0..rect.width.min(DIACRITICS.len() as u16) {
                let Some(cell) = buf.cell_mut((rect.x + dx, rect.y + dy)) else { continue; };
                let col = DIACRITICS[dx as usize];
                // As `split_placeholder_rows` writes them
                cell.set_symbol(&format!("\x1b[38;2;{r};{g};{b}m{PLACEHOLDER}{row}{col}{extra}\x1b[39m"))
                    .set_fg(Color::Reset)
                    .set_diff_option(CellDiffOption::ForcedWidth(std::num::NonZeroU16::MIN));
            }
        }
        self.transmit.take()
    }
}

pub fn delete_all(out: &mut impl Write) -> std::io::Result<()> {
    write!(out, "\x1b_Ga=d\x1b\\")?;
    out.flush()
}

const PLACEHOLDER: char = '\u{10EEEE}';

/// Rewrite the Kitty unicode-placeholder rows ratatui-image rendered in
/// `rect` so every cell carries its own placeholder (explicit row + column
/// diacritics) instead of counting on from the row's first cell. Each cell then diffs independently: overlays drawn later simply
/// overwrite the cells they cover, and ratatui restores the image cells
/// when the overlay moves or closes. Any image transmission embedded in the
/// first cell is moved to `transmits` so covering that cell can't drop it.
pub fn split_placeholder_rows(buf: &mut Buffer, rect: Rect, transmits: &mut Vec<String>) {
    for y in rect.top()..rect.bottom() {
        let Some(first) = buf.cell((rect.x, y)) else { return; };
        // First cell: [transmit] PH <row><col 0><id extra>, the id as its color; then a bare PH per cell
        let sym = first.symbol();
        let Some(start) = sym.find(PLACEHOLDER) else { continue; };
        let Color::Rgb(r, g, b) = first.fg else { continue; };
        let id_color = format!("\x1b[38;2;{r};{g};{b}m");
        let mut marks = sym[start + PLACEHOLDER.len_utf8()..].chars();
        let (Some(row), Some(_col0), Some(extra)) = (marks.next(), marks.next(), marks.next()) else {
            continue;
        };
        if start > 0 {
            transmits.push(sym[..start].to_string());
        }
        let width = (0..rect.width)
            .take_while(|dx| buf.cell((rect.x + dx, y)).is_some_and(|c| c.symbol().contains(PLACEHOLDER)))
            .count() as u16;

        for dx in 0..width {
            let Some(cell) = buf.cell_mut((rect.x + dx, y)) else { break; };
            let col = DIACRITICS.get(dx as usize).copied().unwrap_or(DIACRITICS[0]);
            // The id lives in the fg color; reset it so it can't leak into
            // the next cell (ratatui believes this cell's fg is Reset).
            cell.set_symbol(&format!("{id_color}{PLACEHOLDER}{row}{col}{extra}\x1b[39m"))
                .set_fg(Color::Reset)
                .set_diff_option(CellDiffOption::ForcedWidth(std::num::NonZeroU16::MIN));
        }
    }
}

/// Kitty's row/column diacritics, from
/// https://sw.kovidgoyal.net/kitty/_downloads/1792bad15b12979994cd6ecc54c967a6/rowcolumn-diacritics.txt
static DIACRITICS: [char; 297] = [
    '\u{305}', '\u{30D}', '\u{30E}', '\u{310}', '\u{312}', '\u{33D}', '\u{33E}', '\u{33F}',
    '\u{346}', '\u{34A}', '\u{34B}', '\u{34C}', '\u{350}', '\u{351}', '\u{352}', '\u{357}',
    '\u{35B}', '\u{363}', '\u{364}', '\u{365}', '\u{366}', '\u{367}', '\u{368}', '\u{369}',
    '\u{36A}', '\u{36B}', '\u{36C}', '\u{36D}', '\u{36E}', '\u{36F}', '\u{483}', '\u{484}',
    '\u{485}', '\u{486}', '\u{487}', '\u{592}', '\u{593}', '\u{594}', '\u{595}', '\u{597}',
    '\u{598}', '\u{599}', '\u{59C}', '\u{59D}', '\u{59E}', '\u{59F}', '\u{5A0}', '\u{5A1}',
    '\u{5A8}', '\u{5A9}', '\u{5AB}', '\u{5AC}', '\u{5AF}', '\u{5C4}', '\u{610}', '\u{611}',
    '\u{612}', '\u{613}', '\u{614}', '\u{615}', '\u{616}', '\u{617}', '\u{657}', '\u{658}',
    '\u{659}', '\u{65A}', '\u{65B}', '\u{65D}', '\u{65E}', '\u{6D6}', '\u{6D7}', '\u{6D8}',
    '\u{6D9}', '\u{6DA}', '\u{6DB}', '\u{6DC}', '\u{6DF}', '\u{6E0}', '\u{6E1}', '\u{6E2}',
    '\u{6E4}', '\u{6E7}', '\u{6E8}', '\u{6EB}', '\u{6EC}', '\u{730}', '\u{732}', '\u{733}',
    '\u{735}', '\u{736}', '\u{73A}', '\u{73D}', '\u{73F}', '\u{740}', '\u{741}', '\u{743}',
    '\u{745}', '\u{747}', '\u{749}', '\u{74A}', '\u{7EB}', '\u{7EC}', '\u{7ED}', '\u{7EE}',
    '\u{7EF}', '\u{7F0}', '\u{7F1}', '\u{7F3}', '\u{816}', '\u{817}', '\u{818}', '\u{819}',
    '\u{81B}', '\u{81C}', '\u{81D}', '\u{81E}', '\u{81F}', '\u{820}', '\u{821}', '\u{822}',
    '\u{823}', '\u{825}', '\u{826}', '\u{827}', '\u{829}', '\u{82A}', '\u{82B}', '\u{82C}',
    '\u{82D}', '\u{951}', '\u{953}', '\u{954}', '\u{F82}', '\u{F83}', '\u{F86}', '\u{F87}',
    '\u{135D}', '\u{135E}', '\u{135F}', '\u{17DD}', '\u{193A}', '\u{1A17}', '\u{1A75}', '\u{1A76}',
    '\u{1A77}', '\u{1A78}', '\u{1A79}', '\u{1A7A}', '\u{1A7B}', '\u{1A7C}', '\u{1B6B}', '\u{1B6D}',
    '\u{1B6E}', '\u{1B6F}', '\u{1B70}', '\u{1B71}', '\u{1B72}', '\u{1B73}', '\u{1CD0}', '\u{1CD1}',
    '\u{1CD2}', '\u{1CDA}', '\u{1CDB}', '\u{1CE0}', '\u{1DC0}', '\u{1DC1}', '\u{1DC3}', '\u{1DC4}',
    '\u{1DC5}', '\u{1DC6}', '\u{1DC7}', '\u{1DC8}', '\u{1DC9}', '\u{1DCB}', '\u{1DCC}', '\u{1DD1}',
    '\u{1DD2}', '\u{1DD3}', '\u{1DD4}', '\u{1DD5}', '\u{1DD6}', '\u{1DD7}', '\u{1DD8}', '\u{1DD9}',
    '\u{1DDA}', '\u{1DDB}', '\u{1DDC}', '\u{1DDD}', '\u{1DDE}', '\u{1DDF}', '\u{1DE0}', '\u{1DE1}',
    '\u{1DE2}', '\u{1DE3}', '\u{1DE4}', '\u{1DE5}', '\u{1DE6}', '\u{1DFE}', '\u{20D0}', '\u{20D1}',
    '\u{20D4}', '\u{20D5}', '\u{20D6}', '\u{20D7}', '\u{20DB}', '\u{20DC}', '\u{20E1}', '\u{20E7}',
    '\u{20E9}', '\u{20F0}', '\u{2CEF}', '\u{2CF0}', '\u{2CF1}', '\u{2DE0}', '\u{2DE1}', '\u{2DE2}',
    '\u{2DE3}', '\u{2DE4}', '\u{2DE5}', '\u{2DE6}', '\u{2DE7}', '\u{2DE8}', '\u{2DE9}', '\u{2DEA}',
    '\u{2DEB}', '\u{2DEC}', '\u{2DED}', '\u{2DEE}', '\u{2DEF}', '\u{2DF0}', '\u{2DF1}', '\u{2DF2}',
    '\u{2DF3}', '\u{2DF4}', '\u{2DF5}', '\u{2DF6}', '\u{2DF7}', '\u{2DF8}', '\u{2DF9}', '\u{2DFA}',
    '\u{2DFB}', '\u{2DFC}', '\u{2DFD}', '\u{2DFE}', '\u{2DFF}', '\u{A66F}', '\u{A67C}', '\u{A67D}',
    '\u{A6F0}', '\u{A6F1}', '\u{A8E0}', '\u{A8E1}', '\u{A8E2}', '\u{A8E3}', '\u{A8E4}', '\u{A8E5}',
    '\u{A8E6}', '\u{A8E7}', '\u{A8E8}', '\u{A8E9}', '\u{A8EA}', '\u{A8EB}', '\u{A8EC}', '\u{A8ED}',
    '\u{A8EE}', '\u{A8EF}', '\u{A8F0}', '\u{A8F1}', '\u{AAB0}', '\u{AAB2}', '\u{AAB3}', '\u{AAB7}',
    '\u{AAB8}', '\u{AABE}', '\u{AABF}', '\u{AAC1}', '\u{FE20}', '\u{FE21}', '\u{FE22}', '\u{FE23}',
    '\u{FE24}', '\u{FE25}', '\u{FE26}', '\u{10A0F}', '\u{10A38}', '\u{1D185}', '\u{1D186}', '\u{1D187}',
    '\u{1D188}', '\u{1D189}', '\u{1D1AA}', '\u{1D1AB}', '\u{1D1AC}', '\u{1D1AD}', '\u{1D242}', '\u{1D243}',
    '\u{1D244}',
];



#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_cells_match_the_librarys() {
        use ratatui::widgets::StatefulWidget;
        let rect = Rect { x: 2, y: 1, width: 4, height: 3 };
        let img = image::RgbaImage::from_pixel(40, 60, image::Rgba([9, 9, 9, 255]));
        let mut ours = Buffer::empty(Rect { x: 0, y: 0, width: 10, height: 6 });
        let mut staged = stage(&img);
        let sent = staged.render(rect, &mut ours).expect("sent the first time");
        assert_eq!(image_id(&sent), Some(staged.id));
        assert!(staged.render(rect, &mut ours).is_none());

        // The library's cells for an image with the same id
        let mut picker = ratatui_image::picker::Picker::halfblocks();
        picker.set_protocol_type(ratatui_image::picker::ProtocolType::Kitty);
        let mut theirs = Buffer::empty(*ours.area());
        let mut proto = picker.new_resize_protocol(image::DynamicImage::ImageRgba8(img));
        ratatui_image::StatefulImage::new().render(rect, &mut theirs, &mut proto);
        let mut transmits = Vec::new();
        split_placeholder_rows(&mut theirs, rect, &mut transmits);
        let their_id = image_id(&transmits[0]).unwrap();
        let [e, r, g, b] = their_id.to_be_bytes();
        let [oe, or, og, ob] = staged.id.to_be_bytes();
        for p in rect.positions() {
            let want = theirs[p].symbol()
                .replace(&format!("\x1b[38;2;{r};{g};{b}m"), &format!("\x1b[38;2;{or};{og};{ob}m"));
            let want = match want.char_indices().rev().nth(5) {
                // The id's fourth byte is the diacritic before the color reset
                Some((i, c)) if c == DIACRITICS[e as usize] => format!("{}{}{}", &want[..i], DIACRITICS[oe as usize], &want[i + c.len_utf8()..]),
                _ => want,
            };
            assert_eq!(ours[p].symbol(), want, "cell {p:?}");
        }
    }

    #[test]
    fn image_id_from_transmission() {
        assert_eq!(super::image_id("\x1b_Gq=2,i=487046015,a=T,U=1,f=32,m=1;AAAA"), Some(487046015));
        assert_eq!(super::image_id("\x1b_Gq=2,m=0;i=5"), None);
    }

    #[test]
    fn centered_text_stops_at_the_limit() {
        let (s, used) = super::centered_text(0, 0, 2, 20, "A very long place name", (0, 0, 0), None);
        assert_eq!(used, 20);
        assert!(s.contains("A very long place na\x1b[0m"));
        let (_, used) = super::centered_text(0, 0, 2, 20, "Pictures", (0, 0, 0), None);
        assert_eq!(used, 8);
    }
}
