//! Terminal text-list rendering of Mermaid pie charts.
//!
//! A pie chart is two numbers per slice and a name: the honest terminal form
//! is the list itself (title, label, written value, and rounded share).

use std::collections::HashMap;

use mermaid_rs_renderer::layout::{DiagramData, Layout};

use crate::ansi::visible_width;

use super::{gate, printable, Fail, MAX_ROWS};

pub(super) fn pie_list(src: &str, layout: &Layout, cols: usize) -> Result<Vec<String>, Fail> {
    let DiagramData::Pie(pie) = &layout.diagram else {
        return Err(gate("pie without pie data", false));
    };
    if pie.slices.is_empty() {
        return Err(gate("pie data shape not understood", false));
    }
    // Every written slice must reach the list or the chart silently lies
    // with a rounded-away category (review #3, B5).
    let mut written: HashMap<&str, (f32, &str)> = HashMap::new();
    for raw in src.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("%%") {
            continue;
        }
        let head = line.split_whitespace().next().unwrap_or("");
        if head == "pie" {
            let rest = line["pie".len()..].trim_start();
            let rest = rest
                .strip_prefix("showData")
                .map(str::trim_start)
                .unwrap_or(rest);
            let titled = rest
                .strip_prefix("title")
                .is_some_and(|t| t.is_empty() || t.starts_with(char::is_whitespace));
            if !(rest.is_empty() || titled) {
                return Err(gate("a pie line the parser may not understand", false));
            }
            continue;
        }
        if line == "showData" || head == "title" {
            continue;
        }
        let Some((label, value)) = line.rsplit_once(':') else {
            return Err(gate("a pie line the parser may not understand", false));
        };
        let vtext = value.trim();
        let Ok(value) = vtext.parse::<f32>() else {
            return Err(gate("a pie line the parser may not understand", false));
        };
        if !value.is_finite() || value < 0.0 {
            return Err(gate("a pie line the parser may not understand", false));
        }
        let label = label.trim().trim_matches('"');
        if label.is_empty() {
            return Err(gate("a pie line the parser may not understand", false));
        }
        if written.insert(label, (value, vtext)).is_some() {
            return Err(gate(
                "a pie label the chart would merge into one slice",
                false,
            ));
        }
    }
    if written.len() != pie.slices.len() {
        return Err(gate("the pie lost a written slice", false));
    }
    let total: f64 = pie.slices.iter().map(|v| v.value as f64).sum();
    if !total.is_finite() || total <= 0.0 {
        return Err(gate("pie total is zero", false));
    }
    let mut out: Vec<String> = Vec::new();
    if let Some(t) = &pie.title {
        if t.text.lines.len() > 1 {
            return Err(gate("multi-line pie title is not drawn", false));
        }
        if let Some(title) = t.text.lines.first().map(|l| l.trim()) {
            if !title.is_empty() {
                if !printable(title) || visible_width(title) > cols {
                    return Err(gate("pie title is not drawable", false));
                }
                out.push(title.to_string());
                out.push(String::new());
            }
        }
    }
    for sl in &pie.slices {
        if sl.value as f64 / total * 100.0 > 100.5 || sl.label.lines.len() > 1 {
            return Err(gate("pie entry not drawable as text", false));
        }
        let label = sl.label.lines.join(" ");
        let label = label.trim();
        if !printable(label) || label.is_empty() {
            return Err(gate("pie label is not drawable", false));
        }
        let Some((wv, vtext)) = written.remove(label) else {
            return Err(gate("the pie renamed or resized a slice", false));
        };
        if wv.total_cmp(&sl.value) != std::cmp::Ordering::Equal {
            return Err(gate("the pie renamed or resized a slice", false));
        }
        let pct = sl.value as f64 / total * 100.0;
        let share = if pct > 0.0 && pct < 0.05 {
            "<0.1%".to_string()
        } else {
            format!("{pct:.1}%")
        };
        let line = format!("  {label}  [{vtext}]  {share}");
        if visible_width(&line) > cols {
            return Err(gate("a pie label is too wide", false));
        }
        out.push(line);
    }
    if !written.is_empty() {
        return Err(gate("the pie renamed or resized a slice", false));
    }
    if out.len() > MAX_ROWS {
        return Err(gate("pie legend longer than any window", false));
    }
    Ok(out)
}
