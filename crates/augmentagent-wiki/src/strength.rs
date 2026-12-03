use crate::crm_contacts::Strength;

const KEY: &str = "strength";
fn opens_key(line: &str) -> bool {
    line.strip_prefix(KEY).is_some_and(|r| r.starts_with(':'))
}

fn is_continuation(line: &str) -> bool {
    line.starts_with(' ') || line.starts_with('\t') || line.starts_with("- ")
}

fn number(v: f64) -> String {
    if v.fract() == 0.0 {
        format!("{v:.0}")
    } else {
        format!("{v:.1}")
    }
}

pub fn render(s: &Strength) -> String {
    let mut out = format!("{KEY}:\n  score: {}\n", number(s.score));
    if let Some(day) = &s.computed {
        out.push_str(&format!("  computed: {day}\n"));
    }
    if let Some(n) = s.msgs_365d {
        out.push_str(&format!("  msgs_365d: {n}\n"));
    }
    if let Some(n) = s.days_since_last {
        out.push_str(&format!("  days_since_last: {n}\n"));
    }
    if !s.channels.is_empty() {
        out.push_str(&format!("  channels: [{}]\n", s.channels.join(", ")));
    }
    out
}

pub fn apply(page: &str, s: &Strength) -> Option<String> {
    let after = page.strip_prefix("---\n")?;
    let (front, rest) = match after.strip_prefix("---") {
        Some(rest) => ("", rest),
        None => {
            let end = after.find("\n---")?;
            (&after[..end + 1], &after[end + 4..])
        }
    };
    let block = render(s);
    let mut kept = String::with_capacity(front.len() + block.len());
    let mut skipping = false;
    let mut replaced = false;
    for line in front.split_inclusive('\n') {
        if skipping && is_continuation(line) {
            continue;
        }
        skipping = opens_key(line);
        if skipping {
            kept.push_str(&block);
            replaced = true;
        } else {
            kept.push_str(line);
        }
    }
    if !replaced {
        if !kept.is_empty() && !kept.ends_with('\n') {
            kept.push('\n');
        }
        kept.push_str(&block);
    }
    let next = format!("---\n{kept}---{rest}");
    (next != page).then_some(next)
}

