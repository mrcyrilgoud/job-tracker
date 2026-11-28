use comfy_table::modifiers::UTF8_ROUND_CORNERS;
use comfy_table::presets::UTF8_FULL;
use comfy_table::{Attribute, Cell, Color, ContentArrangement, Table};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{self, ErrorKind, Write};

use crate::error::AppError;
use crate::models::{JobDetail, JobListItem, WeeklyActivity};

/// Write a line to `out`, mapping a broken pipe to `Ok(())` so callers can treat
/// it as a successful short-circuit. This is the testable core of
/// [`write_stdout_line`]; tests inject a `Write` that returns `BrokenPipe`.
pub fn write_line<W: Write>(out: &mut W, s: &str) -> io::Result<()> {
    match writeln!(out, "{s}") {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(err),
    }
}

/// Write a line to stdout. On a broken pipe (`jt list | head`, a closed
/// consumer), exit the process with status 0 instead of panicking. Other I/O
/// errors are returned to the caller.
pub fn write_stdout_line(s: &str) -> io::Result<()> {
    let mut out = io::stdout();
    match writeln!(out, "{s}") {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::BrokenPipe => std::process::exit(0),
        Err(err) => Err(err),
    }
}

pub fn print_json<T: serde::Serialize>(data: &T) {
    if let Ok(json) = serde_json::to_string_pretty(data) {
        let _ = write_stdout_line(&json);
    }
}

pub fn print_raw_json(data: &Value) {
    if let Ok(json) = serde_json::to_string_pretty(data) {
        let _ = write_stdout_line(&json);
    }
}

/// Print a `Value` as minified JSON (one line). Used by the compact / `--fields`
/// projection paths, where the goal is the smallest possible payload for agents;
/// unflagged `jt list --json` / `jt get --json` keep the pretty-printed form.
pub fn print_raw_json_minified(data: &Value) {
    if let Ok(json) = serde_json::to_string(data) {
        let _ = write_stdout_line(&json);
    }
}

/// Print the one-object machine-readable error envelope used by `--json`.
pub fn print_json_error(error: &AppError) {
    let parts = error.code_parts();
    let payload = serde_json::json!({
        "ok": false,
        "error": parts,
    });
    let line = serde_json::to_string(&payload).unwrap_or_else(|_| {
        "{\"ok\":false,\"error\":{\"code\":\"error\",\"category\":\"serialization\",\"message\":\"failed to serialize error\"}}".into()
    });
    let _ = write_stdout_line(&line);
}

pub fn status_color(status: &str) -> Color {
    match status.to_lowercase().as_str() {
        "wishlist" => Color::Magenta,
        "applied" => Color::Cyan,
        "interviewing" => Color::Yellow,
        "offer" => Color::Green,
        "rejected" | "withdrawn" | "closed" => Color::DarkGrey,
        _ => Color::White,
    }
}

pub fn format_jobs_table(jobs: &[JobListItem]) {
    if jobs.is_empty() {
        let _ = write_stdout_line("No jobs found.");
        return;
    }

    let mut table = Table::new();
    table
        .load_preset(UTF8_FULL)
        .apply_modifier(UTF8_ROUND_CORNERS)
        .set_content_arrangement(ContentArrangement::Dynamic)
        .set_header(vec![
            Cell::new("ID").add_attribute(Attribute::Bold),
            Cell::new("COMPANY").add_attribute(Attribute::Bold),
            Cell::new("TITLE").add_attribute(Attribute::Bold),
            Cell::new("STATUS").add_attribute(Attribute::Bold),
            Cell::new("APPLIED").add_attribute(Attribute::Bold),
            Cell::new("LOCATION").add_attribute(Attribute::Bold),
            Cell::new("APPEAL").add_attribute(Attribute::Bold),
            Cell::new("EASE").add_attribute(Attribute::Bold),
            Cell::new("CO. STABILITY").add_attribute(Attribute::Bold),
            Cell::new("EMP. STABILITY").add_attribute(Attribute::Bold),
            Cell::new("FAV").add_attribute(Attribute::Bold),
        ]);

    for item in jobs {
        let job = &item.job;
        let id_short = if job.id.len() > 8 {
            &job.id[..8]
        } else {
            &job.id
        };
        let status_c = status_color(&job.status);
        let fav = if job.is_favorite { "★" } else { "" };
        let applied = job.applied_at.as_deref().unwrap_or("-");
        let location = job.location.as_deref().unwrap_or("-");
        let appeal = job
            .appeal
            .map(|score| score.to_string())
            .unwrap_or_else(|| "—".to_string());
        let application_ease = job
            .application_ease
            .map(|score| score.to_string())
            .unwrap_or_else(|| "—".to_string());
        let company_stability = job
            .company_stability
            .map(|score| score.to_string())
            .unwrap_or_else(|| "—".to_string());
        let employment_stability = job
            .employment_stability
            .map(|score| score.to_string())
            .unwrap_or_else(|| "—".to_string());

        table.add_row(vec![
            Cell::new(id_short).fg(Color::DarkGrey),
            Cell::new(&item.company_name).add_attribute(Attribute::Bold),
            Cell::new(&job.title),
            Cell::new(&job.status)
                .fg(status_c)
                .add_attribute(Attribute::Bold),
            Cell::new(applied),
            Cell::new(location),
            Cell::new(appeal),
            Cell::new(application_ease),
            Cell::new(company_stability),
            Cell::new(employment_stability),
            Cell::new(fav).fg(Color::Yellow),
        ]);
    }

    let _ = write_stdout_line(&format!("{table}"));
    let _ = write_stdout_line(&format!("Showing {} job(s).", jobs.len()));
}

pub fn format_job_detail(detail: &JobDetail) {
    let job = &detail.job;
    let company = &detail.company;

    let mut buf = String::new();
    use std::fmt::Write as _;
    let _ = writeln!(buf);
    let _ = writeln!(
        buf,
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
    );
    let _ = writeln!(buf, "  {} — {}", job.title, company.name);
    let _ = writeln!(
        buf,
        "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
    );
    let _ = writeln!(buf, "  ID:          {}", job.id);
    let _ = writeln!(
        buf,
        "  Status:      {} (Favorite: {})",
        job.status.to_uppercase(),
        if job.is_favorite { "Yes ★" } else { "No" }
    );
    if let Some(applied) = &job.applied_at {
        let _ = writeln!(buf, "  Applied:     {}", applied);
    }
    if let Some(location) = &job.location {
        let _ = writeln!(buf, "  Location:    {}", location);
    }
    let _ = writeln!(
        buf,
        "  Appeal:      {}",
        match job.appeal {
            Some(score) => format!("{score} (1-5, 5 = most appealing)"),
            None => "— (1-5, 5 = most appealing)".to_string(),
        }
    );
    let _ = writeln!(
        buf,
        "  Ease:        {}",
        match job.application_ease {
            Some(score) => format!("{score} (1-5, 5 = easiest to apply)"),
            None => "— (1-5, 5 = easiest to apply)".to_string(),
        }
    );
    let _ = writeln!(
        buf,
        "  Company stability: {}",
        match job.company_stability {
            Some(score) => format!("{score} (1-5, 5 = most stable)"),
            None => "— (1-5, 5 = most stable)".to_string(),
        }
    );
    let _ = writeln!(
        buf,
        "  Employment stability: {}",
        match job.employment_stability {
            Some(score) => format!("{score} (1-5, 5 = most secure)"),
            None => "— (1-5, 5 = most secure)".to_string(),
        }
    );
    let _ = writeln!(buf, "  Posting URL: {}", job.url);
    if let Some(careers) = &company.careers_url {
        let _ = writeln!(buf, "  Careers:     {}", careers);
    }
    let _ = writeln!(buf, "  Freshness:   {}", job.posting_state);

    if let Some(desc) = &job.description {
        if !desc.trim().is_empty() {
            let _ = writeln!(buf, "\n  Description:\n  {}", desc.replace('\n', "\n  "));
        }
    }

    if let Some(notes) = &job.notes {
        if !notes.trim().is_empty() {
            let _ = writeln!(buf, "\n  Notes:\n  {}", notes.replace('\n', "\n  "));
        }
    }

    if !detail.events.is_empty() {
        let _ = writeln!(
            buf,
            "\n  Timeline History ({} events):",
            detail.events.len()
        );
        for ev in &detail.events {
            let note_str = ev.note.as_deref().unwrap_or("");
            let _ = writeln!(
                buf,
                "    • [{}] {}{}",
                &ev.occurred_at[..10.min(ev.occurred_at.len())],
                ev.event_type,
                if note_str.is_empty() {
                    String::new()
                } else {
                    format!(": {}", note_str)
                }
            );
        }
    }

    if !detail.attached.is_empty() {
        let _ = writeln!(buf, "\n  Attached Documents:");
        for doc in &detail.attached {
            let _ = writeln!(
                buf,
                "    📎 {} ({}, {} bytes)",
                doc.document.original_filename, doc.attachment.kind, doc.document.size_bytes
            );
        }
    }
    // Trailing blank line to match the previous final `println!()`.
    buf.push('\n');
    // `buf` already ends each line with `\n`; trim one so write_stdout_line's
    // own newline does not double the final blank line.
    if buf.ends_with('\n') {
        buf.pop();
    }
    let _ = write_stdout_line(&buf);
}

pub fn format_stats(counts: &HashMap<String, i64>, weekly: &WeeklyActivity) {
    use std::fmt::Write as _;
    let mut buf = String::new();
    let _ = writeln!(buf);
    let _ = writeln!(buf, "📊 Job Tracker Pipeline Summary");
    let _ = writeln!(buf, "────────────────────────────────────────");
    let statuses = [
        "wishlist",
        "applied",
        "interviewing",
        "offer",
        "rejected",
        "withdrawn",
        "closed",
    ];

    let mut table = Table::new();
    table
        .load_preset(UTF8_FULL)
        .apply_modifier(UTF8_ROUND_CORNERS)
        .set_header(vec![
            Cell::new("STATUS").add_attribute(Attribute::Bold),
            Cell::new("COUNT").add_attribute(Attribute::Bold),
        ]);

    for st in statuses {
        let count = counts.get(st).copied().unwrap_or(0);
        table.add_row(vec![
            Cell::new(st)
                .fg(status_color(st))
                .add_attribute(Attribute::Bold),
            Cell::new(count.to_string()),
        ]);
    }
    let _ = writeln!(buf, "{table}");

    let _ = writeln!(buf, "\n📅 Past 7 Days Activity (Total: {})", weekly.total);
    for day in &weekly.days {
        let marker = if day.is_today { " (Today)" } else { "" };
        let bar = "█".repeat(day.count.min(20) as usize);
        let _ = writeln!(
            buf,
            "  {:5} : {:2}  {}{}",
            day.label, day.count, bar, marker
        );
    }
    buf.push('\n');
    if buf.ends_with('\n') {
        buf.pop();
    }
    let _ = write_stdout_line(&buf);
}

pub fn format_watch_positions(positions: &[JobListItem]) {
    if positions.is_empty() {
        let _ = write_stdout_line("No watch positions found.");
        return;
    }

    let mut table = Table::new();
    table
        .load_preset(UTF8_FULL)
        .apply_modifier(UTF8_ROUND_CORNERS)
        .set_content_arrangement(ContentArrangement::Dynamic)
        .set_header(vec![
            Cell::new("ID").add_attribute(Attribute::Bold),
            Cell::new("COMPANY").add_attribute(Attribute::Bold),
            Cell::new("TITLE").add_attribute(Attribute::Bold),
            Cell::new("PROVIDER").add_attribute(Attribute::Bold),
            Cell::new("STATUS").add_attribute(Attribute::Bold),
            Cell::new("LOCATION").add_attribute(Attribute::Bold),
        ]);

    for item in positions {
        let job = &item.job;
        let id_short = if job.id.len() > 8 {
            &job.id[..8]
        } else {
            &job.id
        };
        let disp = job.watch_disposition.as_deref().unwrap_or("new");
        let location = job.location.as_deref().unwrap_or("-");

        table.add_row(vec![
            Cell::new(id_short).fg(Color::DarkGrey),
            Cell::new(&item.company_name).add_attribute(Attribute::Bold),
            Cell::new(&job.title),
            Cell::new(&job.source).fg(Color::Cyan),
            Cell::new(disp),
            Cell::new(location),
        ]);
    }

    let _ = write_stdout_line(&format!("{table}"));
    let _ = write_stdout_line(&format!("Showing {} watch position(s).", positions.len()));
}

#[cfg(test)]
mod tests {
    use super::write_line;
    use std::io::{self, ErrorKind, Write};

    /// A `Write` that always fails with the configured error kind.
    struct FailingWriter {
        kind: ErrorKind,
    }

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(self.kind, "injected"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(self.kind, "injected"))
        }
    }

    #[test]
    fn write_line_treats_broken_pipe_as_success() {
        let mut out = FailingWriter {
            kind: ErrorKind::BrokenPipe,
        };
        // A broken pipe is swallowed as Ok(()) instead of panicking.
        assert!(write_line(&mut out, "hello").is_ok());
    }

    #[test]
    fn write_line_surfaces_other_io_errors() {
        let mut out = FailingWriter {
            kind: ErrorKind::Other,
        };
        let err = write_line(&mut out, "hello").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Other);
    }

    #[test]
    fn write_line_writes_to_a_buffer() {
        let mut buf: Vec<u8> = Vec::new();
        write_line(&mut buf, "payload").unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "payload\n");
    }
}
