//! Renders a [`MigrationReport`] as a self-contained HTML page (no external files), plus a JSON copy, the same
//! report Ferry 1.0 writes.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::infrastructure::{app_paths, format, log, system_info, system_time};
use crate::json;
use crate::model::{ItemResult, ItemStatus, MachineInfo, MessageLevel, MigrationReport, OperationKind};
use crate::time::{Civil, TICKS_PER_DAY, Timestamp};

/// Saves the report under the reports folder (and an HTML copy in `also_copy_to`). Returns the HTML path.
pub fn save(report: &MigrationReport, also_copy_to: Option<&Path>) -> Result<PathBuf> {
    let mut report = report.clone();
    report.refresh();
    let c = system_time::to_local(report.started_utc);
    let stamp = format!("{:04}{:02}{:02}-{:02}{:02}{:02}", c.year, c.month, c.day, c.hour, c.minute, c.second);
    let machine = match report.kind {
        OperationKind::Capture => report.source.as_ref().map(|m| m.computer_name.clone()),
        _ => report.target.as_ref().map(|m| m.computer_name.clone()),
    }
    .filter(|name| !name.is_empty())
    .unwrap_or_else(system_time::computer_name);
    let name: String = format!("Ferry {} {machine} {stamp}", title(&report))
        .chars()
        .map(|c| if c < ' ' || r#""<>|:*?\/"#.contains(c) { '_' } else { c })
        .collect();

    let html = render(&report);
    let folder = app_paths::reports();
    std::fs::create_dir_all(&folder)?;
    let path = folder.join(format!("{name}.html"));
    std::fs::write(&path, &html)?;
    json::write_file(&path.with_extension("json"), &report)?;
    if let Some(copy) = also_copy_to {
        let copied =
            std::fs::create_dir_all(copy).and_then(|()| std::fs::write(copy.join(format!("{name}.html")), &html));
        if let Err(e) = copied {
            log::warn(format!("Could not copy the report to {}: {e}", copy.display()));
        }
    }
    log::info(format!("Report saved to {}", path.display()));
    Ok(path)
}

/// "saved migration", "sent migration", "restore", "dry run" or "undo".
pub fn title(report: &MigrationReport) -> &'static str {
    match report.kind {
        OperationKind::Capture if report.target.is_none() => "saved migration",
        OperationKind::Capture => "sent migration",
        OperationKind::Restore if report.dry_run => "dry run",
        OperationKind::Restore => "restore",
        OperationKind::Undo => "undo",
        OperationKind::Scan => "report",
    }
}

/// One or two words for how it went.
pub fn outcome(report: &MigrationReport) -> &'static str {
    if report.cancelled {
        "Cancelled"
    } else if report.fatal_error.is_some() {
        "Stopped"
    } else if report.has_failures() {
        "Finished with problems"
    } else if report.has_warnings() {
        "Finished with warnings"
    } else {
        "Finished"
    }
}

/// The whole page.
pub fn render(r: &MigrationReport) -> String {
    let source = e(r.source.as_ref().map_or("", |m| m.computer_name.as_str()));
    let target = e(r.target.as_ref().map_or("", |m| m.computer_name.as_str()));
    let heading = match r.kind {
        OperationKind::Capture => format!("Moved out of {source}"),
        OperationKind::Restore if r.dry_run => format!("Dry run: moving {source} to {target}"),
        OperationKind::Restore => format!("Moved from {source} to {target}"),
        OperationKind::Undo => format!("Undo on {target}"),
        OperationKind::Scan => "Ferry report".into(),
    };
    let failures = r.has_failures();
    let tone = if r.cancelled || failures {
        "bad"
    } else if r.has_warnings() {
        "warn"
    } else {
        "good"
    };
    let duration = if r.finished_utc > r.started_utc {
        format::duration(r.finished_utc.seconds_since(r.started_utc))
    } else {
        String::new()
    };

    let mut s = String::with_capacity(16 * 1024);
    s.push_str(r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">"#);
    let _ = write!(s, "<title>Ferry — {heading}</title><style>{CSS}</style></head><body><main>");
    let _ = write!(s, r#"<header><div class="brand">Ferry</div><h1>{heading}</h1>"#);
    let took = if duration.is_empty() { String::new() } else { format!(" · took {duration}") };
    let _ = write!(s, r#"<p class="meta">{}{took}</p>"#, long_local_time(r.started_utc));
    let _ = write!(s, r#"<span class="badge {tone}">{}</span></header>"#, e(outcome(r)));

    if let Some(fatal) = &r.fatal_error {
        let _ = write!(s, r#"<section class="callout bad"><strong>Stopped:</strong> {}</section>"#, e(fatal));
    }

    let failed = r.items.iter().filter(|i| i.status == ItemStatus::Failed).count() as i64;
    let warned = r.items.iter().filter(|i| i.status == ItemStatus::Warnings).count() as i64;
    let undo = r.kind == OperationKind::Undo;
    s.push_str(r#"<section class="stats">"#);
    stat(&mut s, &format::thousands(r.items.len() as i64), if undo { "groups of changes" } else { "items" }, None);
    stat(
        &mut s,
        &format::thousands(r.total_files() as i64),
        if undo { "changes reversed" } else { "files and settings" },
        None,
    );
    if !undo {
        stat(&mut s, &format::bytes(r.total_bytes()), "of data", None);
    }
    stat(&mut s, &format::thousands(failed), "with problems", (failed > 0).then_some("bad"));
    stat(&mut s, &format::thousands(warned), "with warnings", (warned > 0).then_some("warn"));
    s.push_str("</section>");

    if !r.manual_steps.is_empty() {
        s.push_str(r#"<section><h2>Still to do</h2><p class="hint">Things Ferry couldn't do by itself. Tick them off as you go.</p><ul class="todo">"#);
        for step in &r.manual_steps {
            let _ = write!(s, r#"<li><label><input type="checkbox"> {}</label></li>"#, e(step));
        }
        s.push_str("</ul></section>");
    }
    if !r.programs_not_moved.is_empty() {
        s.push_str("<section><h2>Programs that weren't reinstalled</h2>");
        let _ = write!(
            s,
            r#"<p class="hint">{} from the old PC weren't selected or couldn't be reinstalled. Install the ones you still use.</p><ul class="todo programs">"#,
            e(&format::count(r.programs_not_moved.len() as i64, "program"))
        );
        for program in &r.programs_not_moved {
            let _ = write!(s, r#"<li><label><input type="checkbox"> {}</label></li>"#, e(program));
        }
        s.push_str("</ul></section>");
    }
    if !r.notes.is_empty() {
        s.push_str("<section><h2>Good to know</h2><ul>");
        for note in &r.notes {
            let _ = write!(s, "<li>{}</li>", e(note));
        }
        s.push_str("</ul></section>");
    }

    // By category in migration order, items in the order they ran.
    let mut items: Vec<&ItemResult> = r.items.iter().collect();
    items.sort_by_key(|i| i.category);
    for category in items.chunk_by(|a, b| a.category == b.category) {
        let _ = write!(
            s,
            r#"<section><h2>{}</h2><table><thead><tr><th>Item</th><th>Result</th><th class="num">Files</th><th class="num">Size</th></tr></thead><tbody>"#,
            e(category[0].category.display_name())
        );
        for item in category {
            item_row(&mut s, item);
        }
        s.push_str("</tbody></table></section>");
    }

    s.push_str("<section><h2>Details</h2><dl>");
    machine(&mut s, "Old PC", r.source.as_ref());
    machine(&mut s, "New PC", r.target.as_ref());
    if let Some(package) = &r.package_path {
        detail(&mut s, "Migration file", package);
    }
    if let Some(undo_id) = &r.undo_id {
        detail(
            &mut s,
            "Undo id",
            &format!("{undo_id} — open Ferry and choose \"Undo a migration\" to reverse these changes."),
        );
    }
    if let Some(log_path) = &r.log_path {
        detail(&mut s, "Log file", log_path);
    }
    detail(&mut s, "Ferry version", system_info::app_version());
    s.push_str("</dl></section></main></body></html>");
    s
}

fn item_row(s: &mut String, item: &ItemResult) {
    let (label, class) = match item.status {
        ItemStatus::Succeeded => ("Done", "good"),
        ItemStatus::Warnings => ("Done, with notes", "warn"),
        ItemStatus::Failed => ("Failed", "bad"),
        ItemStatus::Skipped => ("Skipped", "muted"),
        ItemStatus::Pending => ("Not started", "muted"),
    };
    let _ = write!(s, r#"<tr><td><div class="name">{}</div>"#, e(&item.name));
    if !item.group.is_empty() {
        let _ = write!(s, r#"<div class="group">{}</div>"#, e(&item.group));
    }
    let messages: Vec<_> = item.messages.iter().filter(|m| !m.text.is_empty()).collect();
    if !messages.is_empty() {
        let open = matches!(item.status, ItemStatus::Failed | ItemStatus::Warnings) && messages.len() <= 5;
        let _ = write!(
            s,
            r#"<details{}><summary>{}</summary><ul class="messages">"#,
            if open { " open" } else { "" },
            e(&format::count(messages.len() as i64, "note"))
        );
        for m in messages {
            let level = match m.level {
                MessageLevel::Info => "info",
                MessageLevel::Warning => "warning",
                MessageLevel::Error => "error",
            };
            let _ = write!(s, r#"<li class="{level}">{}</li>"#, e(&m.text));
        }
        s.push_str("</ul></details>");
    }
    let _ = write!(s, r#"</td><td><span class="pill {class}">{label}</span></td><td class="num">"#);
    if item.files_done > 0 {
        s.push_str(&format::thousands(item.files_done as i64));
    }
    if item.files_failed > 0 {
        let _ = write!(s, r#" <span class="bad-text">({} failed)</span>"#, format::thousands(item.files_failed as i64));
    }
    let size = if item.bytes_done > 0 { format::bytes(item.bytes_done) } else { String::new() };
    let _ = write!(s, r#"</td><td class="num">{size}</td></tr>"#);
}

fn stat(s: &mut String, value: &str, label: &str, tone: Option<&str>) {
    let tone = tone.map(|t| format!(" {t}")).unwrap_or_default();
    let _ = write!(
        s,
        r#"<div class="stat{tone}"><div class="value">{}</div><div class="label">{}</div></div>"#,
        e(value),
        e(label)
    );
}

fn machine(s: &mut String, label: &str, m: Option<&MachineInfo>) {
    let Some(m) = m else { return };
    let domain = m.domain_name.as_ref().map(|d| format!(" ({d})")).unwrap_or_default();
    let text =
        format!("{} · {} · {} {} · {}{domain}", m.computer_name, m.os_summary(), m.manufacturer, m.model, m.join_type);
    detail(s, label, &text);
}

fn detail(s: &mut String, term: &str, value: &str) {
    let _ = write!(s, "<dt>{}</dt><dd>{}</dd>", e(term), e(value));
}

/// "Friday 4 December 2026, 14:05" in this PC's time zone.
pub fn long_local_time(t: Timestamp) -> String {
    const DAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    let c = system_time::to_local(t);
    // 0001-01-01 was a Monday.
    let date = Timestamp::from_civil(Civil { year: c.year, month: c.month, day: c.day, ..Civil::default() });
    let weekday = DAYS[(date.ticks().div_euclid(TICKS_PER_DAY)).rem_euclid(7) as usize];
    let month = MONTHS.get(c.month.saturating_sub(1) as usize).copied().unwrap_or("");
    format!("{weekday} {} {month} {}, {:02}:{:02}", c.day, c.year, c.hour, c.minute)
}

/// HTML-escapes text for element content and quoted attributes.
fn e(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

const CSS: &str = r#":root{--bg:#f6f7f9;--card:#fff;--text:#1b1f24;--muted:#5d6672;--line:#e3e6ea;--accent:#0b6bcb;
--good:#1a7f37;--good-bg:#e6f4ea;--warn:#9a6700;--warn-bg:#fff4d6;--bad:#c62828;--bad-bg:#fdeaea;--muted-bg:#eef0f3}
@media (prefers-color-scheme:dark){:root{--bg:#14171b;--card:#1d2127;--text:#e8eaed;--muted:#9aa3ad;--line:#2d333b;--accent:#4aa3ff;
--good:#5fd07a;--good-bg:#173d22;--warn:#e3b341;--warn-bg:#3d3013;--bad:#ff7b72;--bad-bg:#45191a;--muted-bg:#272c33}}
*{box-sizing:border-box}body{margin:0;background:var(--bg);color:var(--text);font:15px/1.5 "Segoe UI Variable Text","Segoe UI",system-ui,sans-serif}
main{max-width:960px;margin:0 auto;padding:32px 16px 64px}
header{margin-bottom:24px}.brand{font-weight:700;color:var(--accent);letter-spacing:.04em;text-transform:uppercase;font-size:12px}
h1{font-size:28px;margin:4px 0 4px;font-weight:600}h2{font-size:18px;margin:0 0 12px;font-weight:600}
.meta,.hint,.group{color:var(--muted)}.meta{margin:0 0 12px}.hint{margin:-6px 0 12px}
section{background:var(--card);border:1px solid var(--line);border-radius:12px;padding:20px;margin-bottom:16px}
.stats{display:grid;grid-template-columns:repeat(auto-fit,minmax(140px,1fr));gap:12px;background:none;border:0;padding:0}
.stat{background:var(--card);border:1px solid var(--line);border-radius:12px;padding:14px 16px}
.stat .value{font-size:24px;font-weight:600}.stat .label{color:var(--muted);font-size:13px}
.stat.bad .value{color:var(--bad)}.stat.warn .value{color:var(--warn)}
.badge,.pill{display:inline-block;border-radius:999px;padding:2px 10px;font-size:13px;font-weight:600;white-space:nowrap}
.good{background:var(--good-bg);color:var(--good)}.warn{background:var(--warn-bg);color:var(--warn)}
.bad{background:var(--bad-bg);color:var(--bad)}.muted{background:var(--muted-bg);color:var(--muted)}
.callout{border-color:transparent}.bad-text{color:var(--bad)}
table{width:100%;border-collapse:collapse}th,td{text-align:left;padding:10px 8px;border-top:1px solid var(--line);vertical-align:top}
thead th{border-top:0;color:var(--muted);font-weight:600;font-size:13px}.num{text-align:right;white-space:nowrap}
.name{font-weight:500}.group{font-size:13px}details{margin-top:4px}summary{cursor:pointer;color:var(--accent);font-size:13px}
ul{margin:0;padding-left:20px}.messages{font-size:13px;margin-top:6px}.messages .warning{color:var(--warn)}.messages .error{color:var(--bad)}
.todo{list-style:none;padding:0}.todo li{padding:6px 0;border-top:1px solid var(--line)}.todo li:first-child{border-top:0}
.todo input{margin-right:8px}.programs{columns:2;column-gap:24px;font-size:13px}.programs li{break-inside:avoid;border-top:0;padding:3px 0}
@media (max-width:700px){.programs{columns:1}}dl{display:grid;grid-template-columns:max-content 1fr;gap:6px 16px;margin:0}dt{color:var(--muted)}dd{margin:0;word-break:break-word}
@media (max-width:600px){th:nth-child(3),td:nth-child(3){display:none}h1{font-size:22px}}
@media print{body{background:#fff}section,.stat{break-inside:avoid}}"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ItemMessage, MigrationCategory};
    use crate::test_support;

    fn report() -> MigrationReport {
        let mut r = MigrationReport::new(OperationKind::Restore);
        r.source = Some(MachineInfo { computer_name: "OLD<PC>".into(), ..Default::default() });
        r.target = Some(MachineInfo { computer_name: "NEWPC".into(), ..Default::default() });
        r.finished_utc = r.started_utc.add_seconds(75.0);
        r.manual_steps.push("Sign in to OneDrive & check".into());
        r.items.push(ItemResult {
            item_id: "files:docs".into(),
            name: "Documents".into(),
            category: MigrationCategory::Files,
            status: ItemStatus::Failed,
            files_done: 0,
            files_failed: 2,
            messages: vec![ItemMessage { level: MessageLevel::Error, text: "Access <denied>".into() }],
            ..Default::default()
        });
        r.items.push(ItemResult {
            item_id: "wifi:home".into(),
            name: "Home Wi-Fi".into(),
            category: MigrationCategory::WindowsSettings,
            status: ItemStatus::Succeeded,
            files_done: 1,
            bytes_done: 2048,
            ..Default::default()
        });
        r
    }

    #[test]
    fn the_page_escapes_text_and_lists_categories_in_migration_order() {
        let html = render(&report());
        assert!(html.contains("Moved from OLD&lt;PC&gt; to NEWPC"));
        assert!(!html.contains("OLD<PC>"));
        assert!(html.contains("Access &lt;denied&gt;"));
        assert!(html.contains("Sign in to OneDrive &amp; check"));
        assert!(html.contains("Finished with problems"));
        assert!(html.contains("took 1 min 15 sec"));
        let heading = |c: MigrationCategory| html.find(&format!("<h2>{}</h2>", e(c.display_name()))).unwrap();
        assert!(heading(MigrationCategory::WindowsSettings) < heading(MigrationCategory::Files));
        assert!(html.contains("<h2>Files &amp; folders</h2>"));
        assert!(html.contains(r#"<details open>"#));
        assert!(html.contains("(2 failed)"));
    }

    #[test]
    fn titles_and_outcomes_match_ferry_1_0() {
        let mut r = report();
        assert_eq!(title(&r), "restore");
        r.dry_run = true;
        assert_eq!(title(&r), "dry run");
        r.kind = OperationKind::Capture;
        assert_eq!(title(&r), "sent migration");
        r.target = None;
        assert_eq!(title(&r), "saved migration");
        r.cancelled = true;
        assert_eq!(outcome(&r), "Cancelled");
        r.cancelled = false;
        r.items.clear();
        assert_eq!(outcome(&r), "Finished");
    }

    #[test]
    fn saving_writes_html_and_json_with_totals() {
        test_support::init();
        let copy = test_support::new_folder("report-copy");
        let path = save(&report(), Some(&copy)).unwrap();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("Ferry restore NEWPC "), "{name}");
        assert!(copy.join(&name).is_file());
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path.with_extension("json")).unwrap()).unwrap();
        assert_eq!(saved["totalBytes"], 2048);
        assert_eq!(saved["hasFailures"], true);
    }

    #[test]
    fn dates_read_like_dotnet_long_dates() {
        let text = long_local_time(Timestamp::now());
        let today = system_time::local_now();
        assert!(text.contains(&format!(" {} ", today.day)) && text.contains(&today.year.to_string()), "{text}");
        // 2026-12-04 is a Friday whatever the time zone does to the hour.
        let friday = Timestamp::from_civil(Civil { year: 2026, month: 12, day: 4, hour: 12, ..Civil::default() });
        assert!(long_local_time(friday).starts_with("Friday 4 December 2026"));
    }
}
