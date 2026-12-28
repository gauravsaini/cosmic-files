// SPDX-License-Identifier: GPL-3.0-only
//! macOS Finder `Spacebar` Quick Look preview builder for PDFs, source code/text, folders, and binaries.

use cosmic::{
    Element,
    iced::{Alignment, Border, Color, ContentFit, Font, Length, font::Family},
    theme,
    widget::{self, container, divider, icon, scrollable},
};
use mime_guess::mime;
use std::{
    collections::HashMap,
    fs::{self, File},
    io::Read,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, LazyLock, Mutex},
    time::SystemTime,
};

use crate::{
    config::IconSizes,
    format_size,
    item::Item,
    tab::Message,
};

const MAX_PREVIEW_BYTES: usize = 32 * 1024;
const MAX_PREVIEW_LINES: usize = 320;
const MAX_CACHE_ENTRIES: usize = 64;

#[derive(Clone, Debug)]
enum CachedPreview {
    Document {
        badge: String,
        subtitle: String,
        body: String,
    },
    Metadata {
        kind_label: String,
        size_label: String,
        modified_label: String,
        permissions_label: String,
        location_label: String,
    },
}

static PREVIEW_CACHE: LazyLock<Mutex<HashMap<(PathBuf, Option<SystemTime>), Arc<CachedPreview>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn format_system_time_utc(st: Option<SystemTime>) -> String {
    let Some(st) = st else {
        return String::from("Unknown");
    };
    let Ok(dur) = st.duration_since(SystemTime::UNIX_EPOCH) else {
        return String::from("Unknown");
    };
    let secs = dur.as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    // Howard Hinnant civil_from_days algorithm
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let mut y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    format!("{y:04}-{m:02}-{d:02} {hour:02}:{minute:02}:{second:02} UTC")
}

fn format_unix_mode(mode: u32, is_dir: bool) -> String {
    let kind = if is_dir { 'd' } else { '-' };
    let bit = |mask: u32, ch: char| if (mode & mask) != 0 { ch } else { '-' };
    format!(
        "{kind}{}{}{}{}{}{}{}{}{} ({:04o})",
        bit(0o400, 'r'),
        bit(0o200, 'w'),
        bit(0o100, 'x'),
        bit(0o040, 'r'),
        bit(0o020, 'w'),
        bit(0o010, 'x'),
        bit(0o004, 'r'),
        bit(0o002, 'w'),
        bit(0o001, 'x'),
        mode & 0o7777
    )
}

fn is_known_text_extension(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let lower_name = name.to_ascii_lowercase();
    if matches!(
        lower_name.as_str(),
        "makefile"
            | "justfile"
            | "dockerfile"
            | "cargo.lock"
            | "readme"
            | "license"
            | ".gitignore"
            | ".inputrc"
            | ".zshrc"
            | ".bashrc"
    ) {
        return true;
    }
    let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "rs" | "py"
            | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "json"
            | "jsonl"
            | "toml"
            | "yaml"
            | "yml"
            | "ron"
            | "md"
            | "markdown"
            | "txt"
            | "log"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "cc"
            | "go"
            | "java"
            | "kt"
            | "swift"
            | "html"
            | "htm"
            | "css"
            | "scss"
            | "xml"
            | "svg"
            | "sql"
            | "ini"
            | "conf"
            | "cfg"
            | "service"
            | "desktop"
            | "csv"
            | "tsv"
            | "tex"
    )
}

fn cap_lines(raw: &str) -> (String, usize, bool) {
    let mut lines_out = Vec::with_capacity(MAX_PREVIEW_LINES.min(64));
    let mut total_lines = 0usize;
    let mut truncated = false;
    for line in raw.lines() {
        total_lines += 1;
        if lines_out.len() < MAX_PREVIEW_LINES {
            lines_out.push(line);
        } else {
            truncated = true;
        }
    }
    let mut joined = lines_out.join("\n");
    if joined.is_empty() {
        joined = String::from("(Empty document)");
    } else if truncated {
        joined.push_str("\n\n... [Quick Look truncated preview at 320 lines] ...");
    }
    (joined, total_lines, truncated)
}

fn extract_pdf_preview(path: &Path, byte_len: u64) -> Option<CachedPreview> {
    let output = Command::new("/usr/bin/pdftotext")
        .args(["-l", "4", "-layout", "-enc", "UTF-8"])
        .arg(path)
        .arg("-")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let slice = &output.stdout[..output.stdout.len().min(MAX_PREVIEW_BYTES)];
    let text = String::from_utf8_lossy(slice);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Some(CachedPreview::Document {
            badge: String::from("PDF Document"),
            subtitle: format!("{}  |  Scanned or image-only PDF (first 4 pages contain no selectable text)", format_size(byte_len)),
            body: String::from("(No extractable text layer in first 4 pages. Press Cmd+O to open in full PDF viewer.)"),
        });
    }
    let (body, line_count, _) = cap_lines(trimmed);
    Some(CachedPreview::Document {
        badge: String::from("PDF Quick Look (Pages 1-4)"),
        subtitle: format!("{}  |  {} extracted lines", format_size(byte_len), line_count),
        body,
    })
}

fn read_text_preview(path: &Path, mime_str: &str, force_text: bool) -> Option<CachedPreview> {
    let mut file = File::open(path).ok()?;
    let byte_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut buf = vec![0u8; MAX_PREVIEW_BYTES.min(byte_len as usize).max(1)];
    let n = file.read(&mut buf).ok()?;
    buf.truncate(n);

    if n == 0 {
        return Some(CachedPreview::Document {
            badge: mime_str.to_string(),
            subtitle: String::from("0 B  |  0 lines"),
            body: String::from("(Empty file)"),
        });
    }

    // Reject binary files containing NUL bytes unless UTF-8 cleanly decodes without NUL
    if buf[..n.min(4096)].contains(&0) {
        return None;
    }
    let decoded = match std::str::from_utf8(&buf) {
        Ok(s) => s.to_string(),
        Err(err) if err.valid_up_to() > 0 && (err.valid_up_to() + 4 >= n) => {
            String::from_utf8_lossy(&buf[..err.valid_up_to()]).into_owned()
        }
        Err(_) if force_text => String::from_utf8_lossy(&buf).into_owned(),
        Err(_) => return None,
    };

    let (body, line_count, byte_truncated) = cap_lines(&decoded);
    let trunc_note = if (n as u64) < byte_len || byte_truncated {
        " (previewing first 32 KB)"
    } else {
        ""
    };
    Some(CachedPreview::Document {
        badge: mime_str.to_string(),
        subtitle: format!("{}{}  |  {} lines", format_size(byte_len), trunc_note, line_count),
        body,
    })
}

fn build_preview(item: &Item) -> Arc<CachedPreview> {
    let mtime = item
        .file_metadata()
        .and_then(|m| m.modified().ok());
    if let Some(path) = item.path_opt() {
        let key = (path.clone(), mtime);
        if let Ok(guard) = PREVIEW_CACHE.lock()
            && let Some(cached) = guard.get(&key)
        {
            return Arc::clone(cached);
        }

        let mime_str = item.mime.essence_str();
        let is_pdf = mime_str == "application/pdf"
            || path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("pdf"));

        let meta_opt = fs::metadata(path).ok();
        let is_dir = meta_opt.as_ref().is_some_and(|m| m.is_dir());
        let byte_len = meta_opt.as_ref().map_or(0, |m| m.len());

        let computed = if !is_dir && is_pdf {
            extract_pdf_preview(path, byte_len)
        } else if !is_dir
            && (item.mime.type_() == mime::TEXT || is_known_text_extension(path) || byte_len <= 8 * 1024 * 1024)
        {
            let force = item.mime.type_() == mime::TEXT || is_known_text_extension(path);
            read_text_preview(path, mime_str, force)
        } else {
            None
        };

        let resolved = Arc::new(computed.unwrap_or_else(|| {
            let size_label = if is_dir {
                match fs::read_dir(path) {
                    Ok(rd) => format!("{} items", rd.take(10_000).count()),
                    Err(_) => String::from("Folder"),
                }
            } else {
                format_size(byte_len)
            };
            let modified_label = format_system_time_utc(mtime.or_else(|| meta_opt.as_ref().and_then(|m| m.modified().ok())));
            let permissions_label = meta_opt
                .as_ref()
                .map(|m| format_unix_mode(m.permissions().mode(), is_dir))
                .unwrap_or_else(|| String::from("Unavailable"));
            CachedPreview::Metadata {
                kind_label: if is_dir {
                    String::from("Folder")
                } else {
                    mime_str.to_string()
                },
                size_label,
                modified_label,
                permissions_label,
                location_label: path.display().to_string(),
            }
        }));

        if let Ok(mut guard) = PREVIEW_CACHE.lock() {
            if guard.len() >= MAX_CACHE_ENTRIES {
                guard.clear();
            }
            guard.insert(key, Arc::clone(&resolved));
        }
        return resolved;
    }

    Arc::new(CachedPreview::Metadata {
        kind_label: item.mime.essence_str().to_string(),
        size_label: String::from("Virtual item"),
        modified_label: String::from("Unavailable"),
        permissions_label: String::from("Unavailable"),
        location_label: item
            .location_opt
            .as_ref()
            .map_or_else(|| item.display_name.clone(), ToString::to_string),
    })
}

pub fn view_item<'a>(item: &'a Item) -> Element<'a, Message> {
    let preview = build_preview(item);
    let spacing = theme::spacing();
    let mono_font = Font {
        family: Family::Name("JetBrains Mono"),
        ..Font::MONOSPACE
    };

    let card_style = |t: &cosmic::Theme| {
        let c = t.cosmic();
        let mut bg: Color = c.bg_color().into();
        bg.a = 0.94;
        container::Style {
            background: Some(bg.into()),
            border: Border {
                color: c.bg_divider().into(),
                width: 1.0,
                radius: c.radius_m().into(),
            },
            ..Default::default()
        }
    };

    match preview.as_ref() {
        CachedPreview::Document {
            badge,
            subtitle,
            body,
        } => {
            let header = widget::row::with_capacity(3)
                .align_y(Alignment::Center)
                .spacing(spacing.space_xs)
                .push(
                    icon::icon(item.icon_handle_list.clone())
                        .size(20)
                        .content_fit(ContentFit::Contain),
                )
                .push(widget::text::body(badge.clone()).font(cosmic::font::bold()))
                .push(widget::text::caption(subtitle.clone()));

            let body_scroll = scrollable(
                container(
                    widget::text(body.clone())
                        .font(mono_font)
                        .size(13),
                )
                .width(Length::Fill)
                .padding([spacing.space_xs, spacing.space_s]),
            )
            .width(Length::Fill)
            .height(Length::Fill);

            let card = container(
                widget::column::with_capacity(3)
                    .spacing(spacing.space_xs)
                    .padding(spacing.space_s)
                    .push(header)
                    .push(divider::horizontal::default())
                    .push(body_scroll),
            )
            .max_width(960.0)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(card_style);

            container(card)
                .width(Length::Fill)
                .height(Length::Fill)
                .padding([spacing.space_xs, spacing.space_m])
                .center(Length::Fill)
                .into()
        }
        CachedPreview::Metadata {
            kind_label,
            size_label,
            modified_label,
            permissions_label,
            location_label,
        } => {
            let info_row = |label: &'static str, val: String| -> Element<'a, Message> {
                widget::row::with_capacity(2)
                    .spacing(spacing.space_s)
                    .align_y(Alignment::Center)
                    .push(
                        widget::text::caption(label)
                            .font(cosmic::font::bold())
                            .width(Length::Fixed(110.0)),
                    )
                    .push(widget::text::body(val).width(Length::Fill))
                    .into()
            };

            let card = container(
                widget::column::with_capacity(9)
                    .align_x(Alignment::Center)
                    .spacing(spacing.space_xs)
                    .padding(spacing.space_m)
                    .push(
                        icon::icon(item.icon_handle_grid.clone())
                            .size(IconSizes::default().grid().max(96))
                            .content_fit(ContentFit::Contain),
                    )
                    .push(widget::text::title3(item.display_name.clone()))
                    .push(widget::text::caption(format!("{kind_label}  —  {size_label}")))
                    .push(divider::horizontal::default())
                    .push(info_row("Kind", kind_label.clone()))
                    .push(info_row("Size", size_label.clone()))
                    .push(info_row("Modified", modified_label.clone()))
                    .push(info_row("Permissions", permissions_label.clone()))
                    .push(info_row("Where", location_label.clone())),
            )
            .max_width(560.0)
            .width(Length::Fill)
            .style(card_style);

            container(card)
                .width(Length::Fill)
                .height(Length::Fill)
                .padding(spacing.space_m)
                .center(Length::Fill)
                .into()
        }
    }
}
