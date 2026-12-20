//! The folder page served on loopback and mounted at `/apps/drive/`.
//!
//! The page lists the map. A file that is still being fetched is marked
//! loading and is not a download. The page refreshes when the map changes.
//! Links are relative so they stay under `/apps/drive/` inside the portal frame.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::actions::{Body, Decision, Drive, Kind as MapKind, Notice, Reject};
use crate::share::{Person, ShareBook};
use crate::store::{self, Entry, Kind, Store, StoreError, TrashItem};

const WEB_WRITER: [u8; 16] = [0u8; 16];

pub fn render(entries: &[Entry], note: Option<&str>) -> String {
    let book = ShareBook::memory();
    document(
        "Drive",
        &drive_inner(&rows_from_entries(entries), note, 0, &book, &[]),
    )
}

struct Row {
    path: String,
    kind: RowKind,
}

enum RowKind {
    Folder,
    File { size: u64, waiting: bool },
}

impl Row {
    fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }
}

fn rows_from_entries(entries: &[Entry]) -> Vec<Row> {
    entries
        .iter()
        .map(|entry| {
            let kind = match entry.kind {
                Kind::Folder => RowKind::Folder,
                Kind::File { size, .. } => RowKind::File {
                    size,
                    waiting: false,
                },
            };
            Row {
                path: entry.path.clone(),
                kind,
            }
        })
        .collect()
}

fn rows_from_drive(drive: &Drive) -> Vec<Row> {
    drive
        .nodes()
        .iter()
        .map(|(path, node)| {
            let kind = match node.kind {
                MapKind::Folder => RowKind::Folder,
                MapKind::File { size, body, .. } => RowKind::File {
                    size,
                    waiting: body == Body::Wanted,
                },
            };
            Row {
                path: path.clone(),
                kind,
            }
        })
        .collect()
}

fn drive_inner(
    entries: &[Row],
    note: Option<&str>,
    rev: u64,
    book: &ShareBook,
    contacts: &[Person],
) -> String {
    let mut body = format!("<div id=\"drive\" data-rev=\"{rev}\">\n");
    body.push_str(
        "<header class=\"top\">\n<h1><a class=\"nav\" href=\"?raw=1\">Drive</a></h1>\n\
         <a class=\"nav\" href=\"?raw=1&amp;trash=1\">Trash</a>\n</header>\n",
    );
    if let Some(note) = note {
        body.push_str("<p class=\"note\">");
        body.push_str(&esc(note));
        body.push_str("</p>\n");
    }
    body.push_str(&forms(""));
    body.push_str("<section class=\"card\" id=\"drive-list\">\n");
    if entries.is_empty() {
        body.push_str("<p class=\"empty\">This folder is empty.</p>\n");
    } else {
        render_tree(&mut body, entries, "", book, contacts);
    }
    body.push_str("</section>\n");
    body.push_str(&shared_section(book));
    body.push_str("</div>\n");
    body
}

fn document(title: &str, inner: &str) -> String {
    let mut body = String::from(
        "<!DOCTYPE html>\n<html lang=\"en\" data-theme=\"dark\"><head><meta charset=\"utf-8\">\
         <meta name=\"theme-color\" content=\"#070605\"><title>",
    );
    body.push_str(title);
    body.push_str("</title>\n<script>");
    body.push_str(
        "(function () {\
           var theme = \"dark\";\
           try {\
             var saved = localStorage.getItem(\"pnet-theme\");\
             if (saved === \"light\" || saved === \"dark\") theme = saved;\
           } catch (e) {}\
           document.documentElement.setAttribute(\"data-theme\", theme);\
           var meta = document.querySelector('meta[name=\"theme-color\"]');\
           if (meta) meta.setAttribute(\"content\", theme === \"light\" ? \"#f3eee4\" : \"#070605\");\
         })();",
    );
    body.push_str("</script>\n<style>");
    body.push_str(PAGE_CSS);
    body.push_str("</style></head><body>\n<main>\n");
    body.push_str(inner);
    body.push_str("</main>\n");
    body.push_str(PAGE_BEHAVIOR);
    body.push_str(THEME_SYNC);
    body.push_str("</body></html>\n");
    body
}

pub fn http_response(status: u16, reason: &str, html: &str) -> Vec<u8> {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        html.len()
    );
    let mut out = head.into_bytes();
    out.extend_from_slice(html.as_bytes());
    out
}

/// The folder named by `path` on `GET /`. Anything else is not the list page.
pub fn folder_query(request_line: &str) -> Result<Option<String>, ()> {
    let mut parts = request_line.split_whitespace();
    let method = parts.next().ok_or(())?;
    let target = parts.next().ok_or(())?;
    if method != "GET" {
        return Err(());
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != "/" {
        return Ok(None);
    }
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key == "path" {
            return Ok(Some(url_dec(value)));
        }
    }
    Ok(Some(String::new()))
}

const CONFIRM: &str = "onclick=\"event.stopPropagation(); return confirm('Are you sure?');\"";

fn render_tree(
    body: &mut String,
    entries: &[Row],
    parent: &str,
    book: &ShareBook,
    contacts: &[Person],
) {
    let mut children: Vec<&Row> = entries
        .iter()
        .filter(|entry| is_child(parent, &entry.path))
        .collect();
    children.sort_by(|a, b| {
        let af = matches!(a.kind, RowKind::Folder);
        let bf = matches!(b.kind, RowKind::Folder);
        bf.cmp(&af).then_with(|| a.name().cmp(b.name()))
    });
    body.push_str("<ul class=\"tree\">\n");
    for entry in children {
        match entry.kind {
            RowKind::Folder => {
                body.push_str("<li><details data-path=\"");
                body.push_str(&esc(&entry.path));
                body.push_str("\"><summary><span class=\"twist\"></span><span class=\"name\">");
                body.push_str(&esc(entry.name()));
                body.push_str("</span>");
                acts(body, &entry.path, book, contacts);
                body.push_str("</summary>\n");
                body.push_str(&forms(&entry.path));
                if !entries
                    .iter()
                    .any(|other| is_child(&entry.path, &other.path))
                {
                    body.push_str("<p class=\"empty\">This folder is empty.</p>\n");
                } else {
                    render_tree(body, entries, &entry.path, book, contacts);
                }
                body.push_str("</details></li>\n");
            }
            RowKind::File { size, waiting } => {
                body.push_str("<li class=\"file\">");
                if waiting {
                    body.push_str("<span class=\"name\">");
                    body.push_str(&esc(entry.name()));
                    body.push_str(
                        "</span><span class=\"wait\" role=\"status\"><span class=\"spin\"></span>Loading</span>",
                    );
                } else {
                    body.push_str("<a href=\"file?raw=1&amp;path=");
                    body.push_str(&url_enc(&entry.path));
                    body.push_str("\">");
                    body.push_str(&esc(entry.name()));
                    body.push_str("</a>");
                }
                body.push_str("<span class=\"size\">");
                body.push_str(&format_size(size));
                body.push_str("</span>");
                acts(body, &entry.path, book, contacts);
                body.push_str("</li>\n");
            }
        }
    }
    body.push_str("</ul>\n");
}

fn acts(body: &mut String, path: &str, book: &ShareBook, contacts: &[Person]) {
    body.push_str("<span class=\"acts\">");
    share_controls(body, path, book, contacts);
    delete_form(body, path);
    body.push_str("</span>");
}

fn share_controls(body: &mut String, path: &str, book: &ShareBook, contacts: &[Person]) {
    let exact = book.granted_to(path);
    for id in book.audience(path) {
        body.push_str("<span class=\"who\">");
        body.push_str(&esc(&book.alias_of(&id)));
        body.push_str("</span>");
        if !exact.contains(&id) {
            continue;
        }
        body.push_str(
            "<form method=\"post\"><input type=\"hidden\" name=\"action\" value=\"unshare\"><input type=\"hidden\" name=\"path\" value=\"",
        );
        body.push_str(&esc(path));
        body.push_str("\"><input type=\"hidden\" name=\"contact\" value=\"");
        body.push_str(&hex_id(&id));
        body.push_str("\"><button type=\"submit\" ");
        body.push_str(CONFIRM);
        body.push_str(">Unshare</button></form>");
    }
    if contacts.is_empty() {
        return;
    }
    body.push_str(
        "<form method=\"post\" class=\"share\"><input type=\"hidden\" name=\"action\" value=\"share\"><input type=\"hidden\" name=\"path\" value=\"",
    );
    body.push_str(&esc(path));
    body.push_str("\"><select name=\"contact\" required><option value=\"\" disabled selected>Share with</option>");
    for person in contacts {
        body.push_str("<option value=\"");
        body.push_str(&hex_id(&person.id));
        body.push_str("\">");
        body.push_str(&esc(&person.alias));
        body.push_str("</option>");
    }
    body.push_str("</select><button type=\"submit\">Share</button></form>");
}

fn shared_section(book: &ShareBook) -> String {
    let mut body = String::from("<section class=\"card\" id=\"shared\"><h2>Shared</h2>\n");
    let folders = book.shared_folders();
    if folders.is_empty() {
        body.push_str("<p class=\"empty\">No one has shared a file with you.</p>\n");
    } else {
        body.push_str("<ul class=\"tree\">\n");
        for folder in &folders {
            body.push_str("<li><details data-path=\"shared/");
            body.push_str(&hex_id(&folder.contact));
            body.push_str("\"><summary><span class=\"twist\"></span><span class=\"name\">");
            body.push_str(&esc(&folder.alias));
            body.push_str("</span></summary>\n");
            if folder.files.is_empty() {
                body.push_str("<p class=\"empty\">This folder is empty.</p>\n");
            } else {
                render_shared(&mut body, &folder.files, "", &folder.contact);
            }
            body.push_str("</details></li>\n");
        }
        body.push_str("</ul>\n");
    }
    body.push_str("</section>\n");
    body
}

fn render_shared(
    body: &mut String,
    files: &[crate::share::SharedFile],
    parent: &str,
    contact: &[u8; 16],
) {
    let mut children: Vec<&crate::share::SharedFile> = files
        .iter()
        .filter(|file| is_child(parent, &file.path))
        .collect();
    children.sort_by(|a, b| b.folder.cmp(&a.folder).then_with(|| a.path.cmp(&b.path)));
    body.push_str("<ul class=\"tree\">\n");
    for file in children {
        let name = file.path.rsplit('/').next().unwrap_or(&file.path);
        if file.folder {
            body.push_str("<li><details data-path=\"shared/");
            body.push_str(&hex_id(contact));
            body.push('/');
            body.push_str(&esc(&file.path));
            body.push_str("\"><summary><span class=\"twist\"></span><span class=\"name\">");
            body.push_str(&esc(name));
            body.push_str("</span></summary>\n");
            render_shared(body, files, &file.path, contact);
            body.push_str("</details></li>\n");
        } else if file.waiting {
            body.push_str("<li class=\"file\"><span class=\"name\">");
            body.push_str(&esc(name));
            body.push_str(
                "</span><span class=\"wait\" role=\"status\"><span class=\"spin\"></span>Loading</span></li>\n",
            );
        } else {
            body.push_str("<li class=\"file\"><a href=\"file?raw=1&amp;shared=");
            body.push_str(&hex_id(contact));
            body.push_str("&amp;path=");
            body.push_str(&url_enc(&file.path));
            body.push_str("\">");
            body.push_str(&esc(name));
            body.push_str("</a><span class=\"size\">");
            body.push_str(&format_size(file.size));
            body.push_str("</span></li>\n");
        }
    }
    body.push_str("</ul>\n");
}

fn hex_id(id: &[u8; 16]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for byte in id {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

fn parse_id(text: &str) -> Option<[u8; 16]> {
    if text.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    let bytes = text.as_bytes();
    for (index, slot) in out.iter_mut().enumerate() {
        let hi = match bytes[index * 2] {
            b @ b'0'..=b'9' => b - b'0',
            b @ b'a'..=b'f' => b - b'a' + 10,
            b @ b'A'..=b'F' => b - b'A' + 10,
            _ => return None,
        };
        let lo = match bytes[index * 2 + 1] {
            b @ b'0'..=b'9' => b - b'0',
            b @ b'a'..=b'f' => b - b'a' + 10,
            b @ b'A'..=b'F' => b - b'A' + 10,
            _ => return None,
        };
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

fn delete_form(body: &mut String, path: &str) {
    body.push_str("<form method=\"post\"><input type=\"hidden\" name=\"action\" value=\"delete\"><input type=\"hidden\" name=\"path\" value=\"");
    body.push_str(&esc(path));
    body.push_str("\"><button type=\"submit\" ");
    body.push_str(CONFIRM);
    body.push_str(">Delete</button></form>");
}

fn is_child(folder: &str, path: &str) -> bool {
    let rest = if folder.is_empty() {
        path
    } else {
        let Some(rest) = path.strip_prefix(folder) else {
            return false;
        };
        let Some(rest) = rest.strip_prefix('/') else {
            return false;
        };
        rest
    };
    !rest.is_empty() && !rest.contains('/')
}

fn format_size(size: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * 1024;
    const GB: u64 = 1024 * 1024 * 1024;
    if size < KB {
        format!("{size} B")
    } else if size < MB {
        format_unit(size, KB, "KB")
    } else if size < GB {
        format_unit(size, MB, "MB")
    } else {
        format_unit(size, GB, "GB")
    }
}

fn format_unit(size: u64, unit: u64, label: &str) -> String {
    let whole = size / unit;
    let frac = (size % unit) * 10 / unit;
    if frac == 0 {
        format!("{whole} {label}")
    } else {
        format!("{whole}.{frac} {label}")
    }
}

fn esc(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn url_enc(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn url_dec(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn from_hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Repaint when the portal top bar writes `pnet-theme` in another document.
const PAGE_BEHAVIOR: &str = r##"<script>
(function () {
  function openPaths() {
    var paths = [];
    document.querySelectorAll("details[open][data-path]").forEach(function (el) {
      paths.push(el.getAttribute("data-path"));
    });
    return paths;
  }
  function reopen(paths) {
    paths.forEach(function (path) {
      var sel = 'details[data-path="' + path.replace(/"/g, "") + '"]';
      var el = document.querySelector(sel);
      if (el) el.open = true;
    });
  }
  var view = location.search.indexOf("trash=1") >= 0 ? "?raw=1&trash=1" : "?raw=1";
  var shown = "";
  var busy = false;
  function focused() {
    var active = document.activeElement;
    return !!(active && active.form);
  }
  function remember(html) {
    if (html.indexOf('id="trash"') >= 0) view = "?raw=1&trash=1";
    else if (html.indexOf('id="drive"') >= 0) view = "?raw=1";
  }
  function paint(html, paths) {
    var main = document.querySelector("main");
    if (!main) return;
    remember(html);
    shown = html;
    main.innerHTML = html;
    reopen(paths);
  }
  document.addEventListener("click", function (ev) {
    var link = ev.target.closest ? ev.target.closest("a.nav") : null;
    if (!link) return;
    ev.preventDefault();
    var url = link.getAttribute("href") || "?raw=1";
    view = url;
    busy = true;
    var join = url.indexOf("?") >= 0 ? "&" : "?";
    fetch(url + join + "partial=1").then(function (res) {
      return res.text();
    }).then(function (html) {
      busy = false;
      paint(html, []);
    }).catch(function () { busy = false; });
  });
  document.addEventListener("submit", function (ev) {
    var form = ev.target;
    if (!form || form.tagName !== "FORM") return;
    ev.preventDefault();
    var paths = openPaths();
    var folder = form.querySelector('input[name="folder"]');
    if (folder && folder.value) paths.push(folder.value);
    var action = form.getAttribute("action") || "?raw=1";
    busy = true;
    var join = action.indexOf("?") >= 0 ? "&" : "?";
    fetch(action + join + "partial=1", { method: "POST", body: new FormData(form) }).then(function (res) {
      return res.text();
    }).then(function (html) {
      busy = false;
      paint(html, paths);
    }).catch(function () { busy = false; });
  });
  setInterval(function () {
    if (busy || focused()) return;
    var join = view.indexOf("?") >= 0 ? "&" : "?";
    fetch(view + join + "partial=1").then(function (res) {
      return res.text();
    }).then(function (html) {
      if (busy || focused() || html === shown) return;
      paint(html, openPaths());
    }).catch(function () {});
  }, 2000);
})();
</script>
"##;

const THEME_SYNC: &str = r##"<script>
(function () {
  var key = "pnet-theme";
  function paint(theme) {
    document.documentElement.setAttribute("data-theme", theme);
    var meta = document.querySelector('meta[name="theme-color"]');
    if (meta) meta.setAttribute("content", theme === "light" ? "#f3eee4" : "#070605");
  }
  window.addEventListener("storage", function (ev) {
    if (ev.key === key && (ev.newValue === "light" || ev.newValue === "dark")) paint(ev.newValue);
  });
})();
</script>
"##;

const PAGE_CSS: &str = r#"
:root, html[data-theme="dark"] {
  color-scheme: dark;
  --bg: #070605; --bg-glow: #2a2218; --bg-elev: #14110d;
  --ink: #f4efe6; --muted: #b7aa96; --gold: #d4b15a; --gold-hover: #e4c56e;
  --gold-ink: #1a1408; --line: rgba(244, 239, 230, 0.12);
  --card-line: rgba(212, 177, 90, 0.32); --line-strong: rgba(212, 177, 90, 0.45);
  --shadow: 0 16px 36px rgba(0, 0, 0, 0.45);
}
html[data-theme="light"] {
  color-scheme: light;
  --bg: #f3eee4; --bg-glow: #f0e0be; --bg-elev: #fffdf8;
  --ink: #241c14; --muted: #6b5844; --gold: #8d6818; --gold-hover: #6f5010;
  --gold-ink: #fffdf8; --line: rgba(36, 28, 20, 0.1);
  --card-line: rgba(141, 104, 24, 0.28); --line-strong: rgba(141, 104, 24, 0.38);
  --shadow: 0 12px 32px rgba(70, 48, 16, 0.08);
}
* { box-sizing: border-box; }
html, body { margin: 0; min-height: 100%; }
body {
  background: radial-gradient(1100px 520px at 50% -12%, var(--bg-glow) 0%, transparent 58%), var(--bg);
  color: var(--ink);
  font-family: "Segoe UI", system-ui, -apple-system, sans-serif;
  line-height: 1.5;
}
h1 { font-family: Georgia, "Iowan Old Style", Palatino, serif; font-weight: 600; margin: 0; font-size: 1.6rem; }
main { max-width: 56rem; margin: 0 auto; padding: 2rem 1.2rem 3rem; }
a { color: var(--gold); text-decoration: none; }
a:hover { text-decoration: underline; }
.top { display: flex; align-items: baseline; justify-content: space-between; gap: 1rem; }
a.nav {
  color: var(--ink); border: 1px solid var(--line-strong); border-radius: 8px;
  padding: .28rem .7rem; font-weight: 600; white-space: nowrap; text-decoration: none;
}
a.nav:hover { color: var(--gold); border-color: var(--gold); }
.note, .empty, .size { color: var(--muted); }
.note { margin: 0.8rem 0 0; }
.toolbar { display: flex; flex-wrap: wrap; gap: 0.75rem 1.2rem; align-items: center; margin: 1rem 0; }
form { display: flex; gap: 0.5rem; align-items: center; margin: 0; }
input, button { font: inherit; }
input {
  color: var(--ink); background: var(--bg); border: 1px solid var(--line-strong);
  border-radius: 8px; padding: .35rem .6rem;
}
button {
  background: transparent; color: var(--ink); border: 1px solid var(--line-strong);
  border-radius: 8px; font-weight: 600; padding: .28rem .7rem; cursor: pointer;
}
button:hover { color: var(--gold); border-color: var(--gold); }
button.upload { background: var(--gold); color: var(--gold-ink); border: 0; }
button.upload:hover { background: var(--gold-hover); color: var(--gold-ink); }
.card {
  background: var(--bg-elev); border: 1px solid var(--card-line); border-radius: 14px;
  padding: 0.4rem 1.2rem; box-shadow: var(--shadow); margin: 0;
}
.card .empty { margin: 0.8rem 0; }
ul.tree { list-style: none; margin: 0; padding: 0; }
ul.tree ul { margin: 0 0 0.3rem 1.15rem; }
.file, summary {
  display: flex; align-items: center; gap: 0.7rem;
  padding: 0.4rem 0; border-bottom: 1px solid var(--line);
}
summary { cursor: pointer; }
summary::-webkit-details-marker { display: none; }
.twist { width: 0.8rem; color: var(--muted); }
.twist::before { content: "▸"; }
details[open] > summary .twist::before { content: "▾"; }
.name, .file a { flex: 1; min-width: 0; }
.size { color: var(--muted); font-variant-numeric: tabular-nums; }
.acts { margin-left: auto; display: flex; flex-wrap: wrap; gap: 0.35rem; align-items: center; justify-content: flex-end; }
.acts form { margin: 0; }
.who { color: var(--muted); font-size: 0.85rem; }
select { font: inherit; color: var(--ink); background: var(--bg); border: 1px solid var(--line-strong); border-radius: 8px; padding: .28rem .4rem; }
#shared { margin-top: 1.4rem; }
h2 { font-family: Georgia, "Iowan Old Style", Palatino, serif; font-size: 1.25rem; font-weight: 600; margin: 0.4rem 0; }
.wait {
  display: inline-flex; align-items: center; gap: 0.35rem;
  color: var(--gold); white-space: nowrap;
}
.spin {
  width: 0.7rem; height: 0.7rem; border-radius: 50%;
  border: 2px solid var(--line-strong); border-top-color: var(--gold);
  animation: drive-spin 0.8s linear infinite;
}
@keyframes drive-spin { to { transform: rotate(360deg); } }
@media (prefers-reduced-motion: reduce) {
  .spin { animation: none; }
}
"#;

pub fn handle(drive: &mut Drive, store: &mut Store, raw: &[u8]) -> Vec<u8> {
    let mut book = ShareBook::memory();
    handle_with(drive, store, &mut book, &[], raw)
}

pub fn handle_with(
    drive: &mut Drive,
    store: &mut Store,
    book: &mut ShareBook,
    contacts: &[Person],
    raw: &[u8],
) -> Vec<u8> {
    book.protect(store);
    let partial = wants_partial(raw);
    let Some(req) = parse_request(raw) else {
        return http_response(400, "Bad Request", "<p>Bad request.</p>");
    };
    match req {
        Req::List { folder } => list_page(drive, book, contacts, &folder, None, partial),
        Req::Download { path, shared } => {
            if let Some(contact) = shared {
                if book.shared_waiting(contact, &path) {
                    return list_page(
                        drive,
                        book,
                        contacts,
                        "",
                        Some("That file is still loading."),
                        false,
                    );
                }
                return match book.read_shared(contact, &path) {
                    Some(bytes) => file_response(&path, &bytes),
                    None => list_page(
                        drive,
                        book,
                        contacts,
                        "",
                        Some("That file is not in the drive."),
                        false,
                    ),
                };
            }
            let waiting = matches!(
                drive.get(&path).map(|node| &node.kind),
                Some(MapKind::File {
                    body: Body::Wanted,
                    ..
                })
            );
            if waiting {
                list_page(
                    drive,
                    book,
                    contacts,
                    "",
                    Some("That file is still loading."),
                    false,
                )
            } else {
                match store.read_file(&path) {
                    Ok(bytes) => file_response(&path, &bytes),
                    Err(_) => list_page(
                        drive,
                        book,
                        contacts,
                        "",
                        Some("That file is not in the drive."),
                        false,
                    ),
                }
            }
        }
        Req::Mkdir { folder, name } => {
            let back = folder.clone();
            let before = drive.rev();
            let made = child_path(&folder, &name).and_then(|path| {
                submit_notice(
                    drive,
                    store,
                    Notice::FolderAdded {
                        id: page_notice_id(),
                        path,
                        device: WEB_WRITER,
                    },
                )
            });
            if made.is_ok() {
                book.observe(drive, &drive.since(before));
                book.protect(store);
            }
            match made {
                Ok(()) if partial => list_page(drive, book, contacts, &back, None, true),
                Ok(()) => redirect(&back),
                Err(err) => {
                    list_page(drive, book, contacts, &back, Some(&err.to_string()), partial)
                }
            }
        }
        Req::Upload {
            folder,
            name,
            bytes,
        } => {
            let back = folder.clone();
            let before = drive.rev();
            match upload_notice(drive, store, &folder, &name, &bytes) {
                Ok(()) => {
                    book.observe(drive, &drive.since(before));
                    book.protect(store);
                    if partial {
                        list_page(drive, book, contacts, &back, None, true)
                    } else {
                        redirect(&back)
                    }
                }
                Err(err) => {
                    list_page(drive, book, contacts, &back, Some(&err.to_string()), partial)
                }
            }
        }
        Req::Delete { path } => {
            let _ = store.sweep(store::now_ms());
            let back = parent_folder(&path);
            let before = drive.rev();
            match delete_notice(drive, store, &path) {
                Ok(()) => {
                    book.observe(drive, &drive.since(before));
                    book.protect(store);
                    if partial {
                        list_page(drive, book, contacts, &back, None, true)
                    } else {
                        redirect(&back)
                    }
                }
                Err(err) => {
                    list_page(drive, book, contacts, &back, Some(&err.to_string()), partial)
                }
            }
        }
        Req::Share { path, contact } => {
            let back = parent_folder(&path);
            if !contacts.iter().any(|person| person.id == contact) {
                return list_page(
                    drive,
                    book,
                    contacts,
                    &back,
                    Some("That contact has not accepted Drive."),
                    partial,
                );
            }
            match book.grant(drive, contact, &path) {
                Ok(()) if partial => list_page(drive, book, contacts, &back, None, true),
                Ok(()) => redirect(&back),
                Err(err) => {
                    list_page(drive, book, contacts, &back, Some(&err.to_string()), partial)
                }
            }
        }
        Req::Unshare { path, contact } => {
            let back = parent_folder(&path);
            book.revoke(drive, contact, &path);
            if partial {
                list_page(drive, book, contacts, &back, None, true)
            } else {
                redirect(&back)
            }
        }
        Req::Trash => trash_page(drive, store, None, partial),
        Req::Restore { path } => {
            let _ = store.sweep(store::now_ms());
            match submit_notice(
                drive,
                store,
                Notice::Restored {
                    id: page_notice_id(),
                    path,
                },
            ) {
                Ok(()) if partial => trash_page(drive, store, None, true),
                Ok(()) => redirect_trash(),
                Err(err) => trash_page(drive, store, Some(&err.to_string()), partial),
            }
        }
    }
}

fn upload_notice(
    drive: &mut Drive,
    store: &mut Store,
    folder: &str,
    name: &str,
    bytes: &[u8],
) -> Result<(), StoreError> {
    if bytes.len() as u64 > 32 * 1024 * 1024 {
        return Err(StoreError::Io(std::io::Error::other(
            "upload is larger than 32 MiB",
        )));
    }
    let path = child_path(folder, name)?;
    let hash = store.keep_blob(bytes)?;
    let size = bytes.len() as u64;
    let notice = match drive
        .get(&path)
        .map(|node| (node.gen, matches!(node.kind, MapKind::Folder)))
    {
        Some((_, true)) => return Err(StoreError::IsAFolder),
        Some((base, false)) => Notice::FileChanged {
            id: page_notice_id(),
            path,
            size,
            hash,
            device: WEB_WRITER,
            base,
        },
        None => Notice::FileAdded {
            id: page_notice_id(),
            path,
            size,
            hash,
            device: WEB_WRITER,
        },
    };
    submit_notice(drive, store, notice)
}

fn delete_notice(drive: &mut Drive, store: &mut Store, path: &str) -> Result<(), StoreError> {
    let path = store::check_path(path)?;
    let notice = match drive
        .get(&path)
        .map(|node| (node.gen, matches!(node.kind, MapKind::Folder)))
    {
        Some((base, true)) => Notice::FolderRemoved {
            id: page_notice_id(),
            path,
            base,
        },
        Some((base, false)) => Notice::FileRemoved {
            id: page_notice_id(),
            path,
            base,
        },
        None => return Err(StoreError::Missing),
    };
    submit_notice(drive, store, notice)
}

fn submit_notice(drive: &mut Drive, store: &mut Store, notice: Notice) -> Result<(), StoreError> {
    match drive.submit(store, notice) {
        Ok(Decision::Applied { .. }) => Ok(()),
        Ok(Decision::Rejected(reason)) => Err(reject_error(reason)),
        Err(err) => Err(StoreError::Io(std::io::Error::other(err.to_string()))),
    }
}

fn reject_error(reason: Reject) -> StoreError {
    match reason {
        Reject::BadPath => StoreError::BadPath,
        Reject::MissingParent => StoreError::MissingParent,
        Reject::Missing => StoreError::Missing,
        Reject::Taken => StoreError::Taken,
        Reject::IsAFolder => StoreError::IsAFolder,
        Reject::NotAFolder => StoreError::NotAFolder,
        Reject::Stale => StoreError::Io(std::io::Error::other("that file changed")),
        Reject::Hash => StoreError::Io(std::io::Error::other("the file hash does not match")),
        Reject::TooBig => StoreError::Io(std::io::Error::other("upload is larger than 32 MiB")),
        Reject::IntoSelf => {
            StoreError::Io(std::io::Error::other("a folder cannot move into itself"))
        }
    }
}

fn page_notice_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed) | (1_u64 << 63)
}

fn wants_partial(raw: &[u8]) -> bool {
    let Some(line_end) = raw.windows(2).position(|w| w == b"\r\n") else {
        return false;
    };
    let Ok(line) = std::str::from_utf8(&raw[..line_end]) else {
        return false;
    };
    let Some(target) = line.split_whitespace().nth(1) else {
        return false;
    };
    let Some((_, query)) = target.split_once('?') else {
        return false;
    };
    query.split('&').any(|part| part == "partial=1")
}

fn trash_page(drive: &Drive, store: &Store, note: Option<&str>, partial: bool) -> Vec<u8> {
    let inner = trash_inner(store.trash(), note, drive.rev());
    let html = if partial {
        inner
    } else {
        document("Trash", &inner)
    };
    http_response(200, "OK", &html)
}

fn trash_inner(items: &[TrashItem], note: Option<&str>, rev: u64) -> String {
    let mut body = format!("<div id=\"trash\" data-rev=\"{rev}\">\n");
    body.push_str(
        "<header class=\"top\">\n<h1>Trash</h1>\n\
         <a class=\"nav\" href=\"?raw=1\">Drive</a>\n</header>\n\
         <p class=\"note\">Deleted files stay here for 2 days.</p>\n",
    );
    if let Some(note) = note {
        body.push_str("<p class=\"note\">");
        body.push_str(&esc(note));
        body.push_str("</p>\n");
    }
    body.push_str("<section class=\"card\">\n");
    if items.is_empty() {
        body.push_str("<p class=\"empty\">Trash is empty.</p>\n");
    } else {
        body.push_str("<table><tbody>\n");
        for item in items {
            body.push_str("<tr><td class=\"name\">");
            body.push_str(&esc(&item.path));
            body.push_str("</td><td class=\"actions\"><form method=\"post\"><input type=\"hidden\" name=\"action\" value=\"restore\"><input type=\"hidden\" name=\"path\" value=\"");
            body.push_str(&esc(&item.path));
            body.push_str("\"><button type=\"submit\">Restore</button></form></td></tr>\n");
        }
        body.push_str("</tbody></table>\n");
    }
    body.push_str("</section>\n</div>\n");
    body
}

fn redirect_trash() -> Vec<u8> {
    b"HTTP/1.1 303 See Other\r\nLocation: ?raw=1&trash=1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
}

fn list_page(
    drive: &Drive,
    book: &ShareBook,
    contacts: &[Person],
    _folder: &str,
    note: Option<&str>,
    partial: bool,
) -> Vec<u8> {
    let rev = drive.rev().wrapping_add(book.rev());
    let inner = drive_inner(&rows_from_drive(drive), note, rev, book, contacts);
    let html = if partial {
        inner
    } else {
        document("Drive", &inner)
    };
    http_response(200, "OK", &html)
}

fn forms(folder: &str) -> String {
    let folder = esc(folder);
    format!(
        "<div class=\"toolbar\">\
         <form method=\"post\"><input type=\"hidden\" name=\"action\" value=\"mkdir\"><input type=\"hidden\" name=\"folder\" value=\"{folder}\"><input name=\"name\" required placeholder=\"Folder name\"><button type=\"submit\">New folder</button></form>\
         <form method=\"post\" enctype=\"multipart/form-data\"><input type=\"hidden\" name=\"action\" value=\"upload\"><input type=\"hidden\" name=\"folder\" value=\"{folder}\"><input type=\"file\" name=\"file\" required><button class=\"upload\" type=\"submit\">Upload</button></form>\
         </div>\n"
    )
}

fn redirect(folder: &str) -> Vec<u8> {
    let loc = if folder.is_empty() {
        "?raw=1".to_string()
    } else {
        format!("?raw=1&path={}", url_enc(folder))
    };
    format!("HTTP/1.1 303 See Other\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()
}

fn file_response(path: &str, bytes: &[u8]) -> Vec<u8> {
    let name = path.rsplit('/').next().unwrap_or(path);
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename*=UTF-8''{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        url_enc(name),
        bytes.len()
    );
    let mut out = head.into_bytes();
    out.extend_from_slice(bytes);
    out
}

enum Req {
    List {
        folder: String,
    },
    Trash,
    Download {
        path: String,
        shared: Option<[u8; 16]>,
    },
    Share {
        path: String,
        contact: [u8; 16],
    },
    Unshare {
        path: String,
        contact: [u8; 16],
    },
    Mkdir {
        folder: String,
        name: String,
    },
    Upload {
        folder: String,
        name: String,
        bytes: Vec<u8>,
    },
    Delete {
        path: String,
    },
    Restore {
        path: String,
    },
}

fn parse_request(raw: &[u8]) -> Option<Req> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..split]).ok()?;
    let body = &raw[split + 4..];
    let mut lines = head.lines();
    let request = lines.next()?;
    let mut parts = request.split_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let content_type = header(head, "content-type").unwrap_or("");
    let expect = header(head, "content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    if body.len() < expect {
        return None;
    }
    let body = &body[..expect];
    match (method, path) {
        ("GET", "/") if query_value(query, "trash").as_deref() == Some("1") => Some(Req::Trash),
        ("GET", "/") => Some(Req::List {
            folder: query_value(query, "path").unwrap_or_default(),
        }),
        ("GET", "/file") => Some(Req::Download {
            path: query_value(query, "path")?,
            shared: query_value(query, "shared").as_deref().and_then(parse_id),
        }),
        ("POST", "/") => parse_post(content_type, body),
        _ => None,
    }
}

fn parse_post(content_type: &str, body: &[u8]) -> Option<Req> {
    if let Some(boundary) = content_type
        .split(';')
        .filter_map(|part| part.trim().strip_prefix("boundary="))
        .next()
    {
        let fields = parse_multipart(body, boundary.trim_matches('"'))?;
        let action = fields.iter().find(|f| f.name == "action")?.text();
        let folder = fields
            .iter()
            .find(|f| f.name == "folder")
            .map(|f| f.text())
            .unwrap_or_default();
        return match action.as_str() {
            "upload" => {
                let file = fields.iter().find(|f| f.name == "file")?;
                let name = file.filename.clone()?;
                Some(Req::Upload {
                    folder,
                    name,
                    bytes: file.bytes.clone(),
                })
            }
            "mkdir" => Some(Req::Mkdir {
                folder,
                name: field_text(&fields, "name")?,
            }),
            "delete" => Some(Req::Delete {
                path: field_text(&fields, "path")?,
            }),
            "share" => Some(Req::Share {
                path: field_text(&fields, "path")?,
                contact: parse_id(&field_text(&fields, "contact")?)?,
            }),
            "unshare" => Some(Req::Unshare {
                path: field_text(&fields, "path")?,
                contact: parse_id(&field_text(&fields, "contact")?)?,
            }),
            "restore" => Some(Req::Restore {
                path: field_text(&fields, "path")?,
            }),
            _ => None,
        };
    }
    let text = std::str::from_utf8(body).ok()?;
    let action = form_value(text, "action")?;
    match action.as_str() {
        "mkdir" => Some(Req::Mkdir {
            folder: form_value(text, "folder").unwrap_or_default(),
            name: form_value(text, "name")?,
        }),
        "delete" => Some(Req::Delete {
            path: form_value(text, "path")?,
        }),
        "share" => Some(Req::Share {
            path: form_value(text, "path")?,
            contact: parse_id(&form_value(text, "contact")?)?,
        }),
        "unshare" => Some(Req::Unshare {
            path: form_value(text, "path")?,
            contact: parse_id(&form_value(text, "contact")?)?,
        }),
        "restore" => Some(Req::Restore {
            path: form_value(text, "path")?,
        }),
        _ => None,
    }
}

fn field_text(fields: &[Field], name: &str) -> Option<String> {
    Some(fields.iter().find(|field| field.name == name)?.text())
}

struct Field {
    name: String,
    filename: Option<String>,
    bytes: Vec<u8>,
}

impl Field {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

fn parse_multipart(body: &[u8], boundary: &str) -> Option<Vec<Field>> {
    let mark = format!("--{boundary}").into_bytes();
    let mut fields = Vec::new();
    let mut pos = 0;
    while pos < body.len() {
        let start = body[pos..]
            .windows(mark.len())
            .position(|w| w == mark.as_slice())?
            + pos;
        pos = start + mark.len();
        if body.get(pos..pos + 2) == Some(b"--") {
            break;
        }
        if body.get(pos..pos + 2) == Some(b"\r\n") {
            pos += 2;
        }
        let head_end = body[pos..].windows(4).position(|w| w == b"\r\n\r\n")? + pos;
        let head = std::str::from_utf8(&body[pos..head_end]).ok()?;
        pos = head_end + 4;
        let next = body[pos..]
            .windows(mark.len())
            .position(|w| w == mark.as_slice())?
            + pos;
        let mut end = next;
        if end >= 2 && body[end - 2..end] == *b"\r\n" {
            end -= 2;
        }
        let (name, filename) = disposition(head)?;
        fields.push(Field {
            name,
            filename,
            bytes: body[pos..end].to_vec(),
        });
        pos = next;
    }
    Some(fields)
}

fn disposition(head: &str) -> Option<(String, Option<String>)> {
    let line = head.lines().find(|line| {
        line.to_ascii_lowercase()
            .starts_with("content-disposition:")
    })?;
    let mut name = None;
    let mut filename = None;
    for part in line.split(';').skip(1) {
        let part = part.trim();
        if let Some(value) = part.strip_prefix("name=") {
            name = Some(unquote(value));
        } else if let Some(value) = part.strip_prefix("filename=") {
            let value = unquote(value);
            filename = value.rsplit(['/', '\\']).next().map(str::to_string);
        }
    }
    Some((name?, filename))
}

fn unquote(value: &str) -> String {
    value.trim().trim_matches('"').to_string()
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        if key.eq_ignore_ascii_case(name) {
            Some(value.trim())
        } else {
            None
        }
    })
}

fn query_value(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return Some(url_dec(v));
        }
    }
    None
}

fn form_value(body: &str, key: &str) -> Option<String> {
    query_value(body, key)
}

fn child_path(folder: &str, name: &str) -> Result<String, StoreError> {
    if name.is_empty() || name.contains('/') || name.contains('\\') {
        return Err(StoreError::BadPath);
    }
    let path = if folder.is_empty() {
        name.to_string()
    } else {
        format!("{folder}/{name}")
    };
    crate::store::check_path(&path)
}

fn parent_folder(path: &str) -> String {
    path.rsplit_once('/')
        .map(|(parent, _)| parent.to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, size: u64) -> Entry {
        Entry {
            path: path.into(),
            kind: Kind::File {
                hash: [0u8; 32],
                size,
            },
            writer: [0u8; 16],
        }
    }

    fn folder(path: &str) -> Entry {
        Entry {
            path: path.into(),
            kind: Kind::Folder,
            writer: [0u8; 16],
        }
    }

    #[test]
    fn empty_folder_is_not_an_error() {
        let html = render(&[], None);
        assert!(html.contains("This folder is empty."));
        assert!(html.contains("id=\"drive\""));
        assert!(html.contains("data-rev=\"0\""));
        assert!(html.contains("setInterval"));
        assert!(html.contains("html === shown"));
        assert!(html.contains("pnet-theme"));
        assert!(html.contains("data-theme=\"dark\""));
        assert!(html.contains("html[data-theme=\"light\"]"));
        assert!(!html.contains("theme-toggle"));
        assert!(!html.to_ascii_lowercase().contains("error"));
    }

    #[test]
    fn subfolder_lists_only_its_entries() {
        let html = render(
            &[
                file("notes/a.txt", 5),
                folder("notes/2026"),
                folder("notes"),
            ],
            None,
        );
        assert!(html.contains("a.txt"));
        assert!(html.contains("2026"));
        assert!(html.contains("5 B"));
        assert!(html.contains("<details "));
        assert!(html.contains("Are you sure?"));
        let folder_at = html.find("value=\"notes/2026\"").unwrap();
        let file_at = html
            .find("href=\"file?raw=1&amp;path=notes%2Fa.txt\"")
            .unwrap();
        let root_at = html.find("value=\"notes\"").unwrap();
        assert!(root_at < folder_at && folder_at < file_at);
        assert!(html.contains("href=\"?raw=1&amp;trash=1\""));
        assert!(html.contains("class=\"card\""));
        assert!(html.contains("class=\"upload\""));
        assert!(html.contains("partial=1"));
        assert!(html.contains("data-path=\"notes\""));
        assert!(html.contains("New folder"));
        assert!(html.contains("Upload"));
        assert!(html.contains("Delete"));
        assert!(html.contains("Trash"));
        assert!(!html.contains("plan.txt"));
        assert!(html.contains("id=\"shared\""));
        assert!(html.contains("No one has shared a file with you."));
    }

    #[test]
    fn the_page_can_share_a_file_with_a_contact() {
        let dir = std::env::temp_dir().join(format!(
            "pnet-drive-share-page-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = Store::open(&dir).unwrap();
        store.put_file("notes.txt", b"hello", &[0u8; 16]).unwrap();
        let mut drive = Drive::from_store(&store);
        let mut book = ShareBook::open(&dir).unwrap();
        let ada = Person {
            id: [2u8; 16],
            alias: "Ada".into(),
        };
        let listed = String::from_utf8(handle_with(
            &mut drive,
            &mut store,
            &mut book,
            std::slice::from_ref(&ada),
            b"GET /?raw=1 HTTP/1.1\r\n\r\n",
        ))
        .unwrap();
        assert!(listed.contains("Share with"));
        assert!(listed.contains("Ada"));
        assert!(listed.contains("value=\"notes.txt\""));
        let contact = hex_id(&ada.id);
        let body = format!("action=share&path=notes.txt&contact={contact}");
        let mut req = format!(
            "POST / HTTP/1.1\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        req.extend_from_slice(body.as_bytes());
        let shared = handle_with(
            &mut drive,
            &mut store,
            &mut book,
            std::slice::from_ref(&ada),
            &req,
        );
        assert!(std::str::from_utf8(&shared).unwrap().starts_with("HTTP/1.1 303"));
        let again = String::from_utf8(handle_with(
            &mut drive,
            &mut store,
            &mut book,
            std::slice::from_ref(&ada),
            b"GET /?raw=1&partial=1 HTTP/1.1\r\n\r\n",
        ))
        .unwrap();
        assert!(again.contains("Unshare"));
        assert!(again.contains(&contact));

        let packet = crate::wire::encode_share(&Notice::FolderAdded {
            id: 4,
            path: "pics".into(),
            device: [3u8; 16],
        });
        book.set_alias(ada.id, "Ada");
        book.incoming(&mut store, &drive, ada.id, [3u8; 16], [4u8; 16], &packet);
        let shown = String::from_utf8(handle_with(
            &mut drive,
            &mut store,
            &mut book,
            &[ada],
            b"GET /?raw=1 HTTP/1.1\r\n\r\n",
        ))
        .unwrap();
        assert!(shown.contains("id=\"shared\""));
        assert!(shown.contains("pics"));
        assert!(shown.contains("data-path=\"shared/"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn query_keeps_the_folder_and_ignores_raw() {
        assert_eq!(
            folder_query("GET /?raw=1 HTTP/1.1").unwrap(),
            Some(String::new())
        );
        assert_eq!(
            folder_query("GET /?raw=1&path=notes%2F2026 HTTP/1.1").unwrap(),
            Some("notes/2026".into())
        );
        assert_eq!(folder_query("GET /favicon.ico HTTP/1.1").unwrap(), None);
    }

    #[test]
    fn upload_download_mkdir_and_delete() {
        let dir = std::env::temp_dir().join(format!(
            "pnet-drive-page-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = Store::open(&dir).unwrap();
        let mut drive = Drive::new();

        let mkdir = handle(
            &mut drive,
            &mut store,
            b"POST / HTTP/1.1\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: 31\r\n\r\naction=mkdir&folder=&name=notes",
        );
        assert!(std::str::from_utf8(&mkdir)
            .unwrap()
            .starts_with("HTTP/1.1 303"));

        let body = b"hello drive";
        let upload = upload_request("notes", "a.txt", body);
        let uploaded = handle(&mut drive, &mut store, &upload);
        assert!(std::str::from_utf8(&uploaded)
            .unwrap()
            .starts_with("HTTP/1.1 303"));

        let downloaded = handle(
            &mut drive,
            &mut store,
            b"GET /file?path=notes%2Fa.txt HTTP/1.1\r\n\r\n",
        );
        let text = String::from_utf8_lossy(&downloaded);
        let raw = text.split("\r\n\r\n").nth(1).unwrap();
        assert_eq!(raw.as_bytes(), body);

        let removed = handle(
            &mut drive,
            &mut store,
            b"POST / HTTP/1.1\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: 32\r\n\r\naction=delete&path=notes%2Fa.txt",
        );
        assert!(std::str::from_utf8(&removed)
            .unwrap()
            .contains("Location: ?raw=1&path=notes"));
        assert!(store.get("notes/a.txt").unwrap().is_none());
        assert!(drive.get("notes/a.txt").is_none());
        assert_eq!(store.trash()[0].path, "notes/a.txt");

        let listed = handle(&mut drive, &mut store, b"GET /?trash=1 HTTP/1.1\r\n\r\n");
        let listed = String::from_utf8_lossy(&listed);
        assert!(listed.contains("notes/a.txt"));
        assert!(listed.contains("Restore"));

        let restored = handle(
            &mut drive,
            &mut store,
            b"POST / HTTP/1.1\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: 33\r\n\r\naction=restore&path=notes%2Fa.txt",
        );
        assert!(std::str::from_utf8(&restored)
            .unwrap()
            .contains("Location: ?raw=1&trash=1"));
        assert_eq!(store.read_file("notes/a.txt").unwrap(), body);
        assert!(drive.get("notes/a.txt").is_some());
        assert!(store.trash().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_partial_change_returns_the_list_without_a_new_document() {
        let dir = std::env::temp_dir().join(format!("pnet-drive-partial-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = Store::open(&dir).unwrap();
        let mut drive = Drive::new();
        let made = handle(
            &mut drive,
            &mut store,
            b"POST /?raw=1&partial=1 HTTP/1.1\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: 33\r\n\r\naction=mkdir&folder=&name=folder1",
        );
        let text = String::from_utf8_lossy(&made);
        assert!(text.starts_with("HTTP/1.1 200"));
        assert!(text.contains("folder1"));
        assert!(!text.contains("<!DOCTYPE"));
        let trash = handle(
            &mut drive,
            &mut store,
            b"GET /?raw=1&trash=1&partial=1 HTTP/1.1\r\n\r\n",
        );
        let trash = String::from_utf8_lossy(&trash);
        assert!(trash.contains("<h1>Trash</h1>"));
        assert!(trash.contains("id=\"trash\""));
        assert!(trash.contains("href=\"?raw=1\">Drive"));
        assert!(!trash.contains("<!DOCTYPE"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_multipart_restore_is_not_a_bad_request() {
        let dir = std::env::temp_dir().join(format!("pnet-drive-restore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = Store::open(&dir).unwrap();
        let mut drive = Drive::new();
        store.put_file("a.txt", b"hello", &[0u8; 16]).unwrap();
        store.trash_path("a.txt", store::now_ms()).unwrap();
        let body = b"--bound\r\nContent-Disposition: form-data; name=\"action\"\r\n\r\nrestore\r\n--bound\r\nContent-Disposition: form-data; name=\"path\"\r\n\r\na.txt\r\n--bound--\r\n";
        let mut req = format!(
            "POST /?raw=1&partial=1 HTTP/1.1\r\nContent-Type: multipart/form-data; boundary=bound\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        req.extend_from_slice(body);
        let restored = handle(&mut drive, &mut store, &req);
        let text = String::from_utf8_lossy(&restored);
        assert!(text.starts_with("HTTP/1.1 200"), "{text}");
        assert!(!text.contains("Bad request"), "{text}");
        assert_eq!(store.read_file("a.txt").unwrap(), b"hello");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_still_being_fetched_shows_loading_until_the_bytes_arrive() {
        let dir = std::env::temp_dir().join(format!("pnet-drive-loading-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = Store::open(&dir).unwrap();
        let mut drive = Drive::new();
        let bytes = b"wait";
        let hash = {
            use sha2::{Digest, Sha256};
            let hashed = Sha256::digest(bytes);
            let mut hash = [0u8; 32];
            hash.copy_from_slice(&hashed);
            hash
        };
        assert!(matches!(
            drive
                .submit(
                    &mut store,
                    Notice::FileAdded {
                        id: 1,
                        path: "a.txt".into(),
                        size: bytes.len() as u64,
                        hash,
                        device: [1u8; 16],
                    },
                )
                .unwrap(),
            Decision::Applied { .. }
        ));
        let listed = String::from_utf8(handle(
            &mut drive,
            &mut store,
            b"GET /?raw=1 HTTP/1.1\r\n\r\n",
        ))
        .unwrap();
        assert!(listed.contains("a.txt"));
        assert!(listed.contains("role=\"status\""));
        assert!(listed.contains(">Loading</span>"));
        assert!(listed.contains("value=\"a.txt\""));
        assert!(listed.contains("data-rev=\"1\""));
        assert!(!listed.contains("file?raw=1&amp;path=a.txt"));

        let waiting = String::from_utf8(handle(
            &mut drive,
            &mut store,
            b"GET /file?path=a.txt HTTP/1.1\r\n\r\n",
        ))
        .unwrap();
        assert!(waiting.contains("That file is still loading."));
        assert!(!waiting.contains("Content-Disposition"));

        let uploaded = handle(
            &mut drive,
            &mut store,
            &upload_request("", "b.txt", b"hello"),
        );
        assert!(std::str::from_utf8(&uploaded)
            .unwrap()
            .starts_with("HTTP/1.1 303"));
        let both = String::from_utf8(handle(
            &mut drive,
            &mut store,
            b"GET /?raw=1&partial=1 HTTP/1.1\r\n\r\n",
        ))
        .unwrap();
        assert!(both.contains("file?raw=1&amp;path=b.txt"));
        assert!(both.contains(">Loading</span>"));
        assert!(both.contains("data-rev=\"2\""));
        assert!(!both.contains("<!DOCTYPE"));

        drive.supply(&mut store, [1u8; 16], "a.txt", bytes).unwrap();
        let ready = String::from_utf8(handle(
            &mut drive,
            &mut store,
            b"GET /?raw=1&partial=1 HTTP/1.1\r\n\r\n",
        ))
        .unwrap();
        assert!(ready.contains("file?raw=1&amp;path=a.txt"));
        assert!(!ready.contains(">Loading</span>"));
        let downloaded = String::from_utf8(handle(
            &mut drive,
            &mut store,
            b"GET /file?path=a.txt HTTP/1.1\r\n\r\n",
        ))
        .unwrap();
        assert!(downloaded.contains("Content-Disposition"));
        assert_eq!(
            downloaded.split("\r\n\r\n").nth(1).unwrap().as_bytes(),
            bytes
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn upload_request(folder: &str, name: &str, bytes: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(
            b"--bound\r\nContent-Disposition: form-data; name=\"action\"\r\n\r\nupload\r\n",
        );
        body.extend_from_slice(
            b"--bound\r\nContent-Disposition: form-data; name=\"folder\"\r\n\r\n",
        );
        body.extend_from_slice(folder.as_bytes());
        body.extend_from_slice(
            b"\r\n--bound\r\nContent-Disposition: form-data; name=\"file\"; filename=\"",
        );
        body.extend_from_slice(name.as_bytes());
        body.extend_from_slice(b"\"\r\nContent-Type: application/octet-stream\r\n\r\n");
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n--bound--\r\n");
        let mut req = format!(
            "POST / HTTP/1.1\r\nContent-Type: multipart/form-data; boundary=bound\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        req.extend_from_slice(&body);
        req
    }
}
