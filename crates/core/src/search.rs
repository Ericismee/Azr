pub fn score(query: &str, name: &str) -> Option<u32> {
    score_normalized(&query.trim().to_lowercase(), name, true)
}

fn score_normalized(query: &str, name: &str, allow_subsequence: bool) -> Option<u32> {
    if query.is_empty() {
        return None;
    }
    let n_low = name.to_lowercase();
    if n_low == query {
        return Some(1000);
    }
    if n_low.starts_with(query) {
        return Some(900 - (n_low.chars().count() as u32).min(100));
    }
    let words: Vec<&str> = n_low
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    if let Some(i) = words.iter().position(|w| w.starts_with(query)) {
        return Some(800 - (i as u32 * 20).min(100));
    }
    let initials: String = words.iter().filter_map(|w| w.chars().next()).collect();
    if initials.starts_with(query) {
        return Some(700);
    }
    if let Some(pos) = n_low.find(query) {
        return Some(600 - (pos as u32).min(100));
    }
    if !allow_subsequence {
        return None;
    }
    let q: Vec<char> = query.chars().collect();
    let mut qi = 0;
    let mut gaps = 0u32;
    let mut last: Option<usize> = None;
    for (i, c) in n_low.chars().enumerate() {
        if qi < q.len() && c == q[qi] {
            if let Some(l) = last {
                gaps += (i - l - 1) as u32;
            }
            last = Some(i);
            qi += 1;
        }
    }
    (qi == q.len()).then(|| 400u32.saturating_sub(gaps.min(300)))
}

pub fn rank(query: &str, names: &[String], limit: usize) -> Vec<usize> {
    rank_matches(query, names, limit, |_| None, |_| 0, |_| false)
}

pub fn rank_apps(
    query: &str,
    names: &[String],
    limit: usize,
    priority: impl Fn(usize) -> u8,
    usage: impl Fn(usize) -> u32,
) -> Vec<usize> {
    rank_apps_with_aliases(query, names, limit, priority, usage, |_| false)
}

pub fn rank_apps_with_aliases(
    query: &str,
    names: &[String],
    limit: usize,
    priority: impl Fn(usize) -> u8,
    usage: impl Fn(usize) -> u32,
    exact_alias: impl Fn(usize) -> bool,
) -> Vec<usize> {
    rank_matches(
        query,
        names,
        limit,
        |i| Some(priority(i)),
        usage,
        exact_alias,
    )
}

pub fn app_alias(query: &str, name: &str, path: &str) -> bool {
    let name = name.to_lowercase();
    let path = path.to_ascii_lowercase();
    let exe = path.rsplit(['\\', '/']).next().unwrap_or("");
    let aliases: &[&str] = match name.as_str() {
        "command prompt" => &["cmd", "command", "command line", "dấu nhắc lệnh"],
        "windows powershell" => &["powershell", "powershell 5.1"],
        "windows powershell ise" => &["ise", "powershell ise"],
        "file explorer" => &["explorer", "files", "trình quản lý tệp"],
        "task manager" => &["taskmgr", "task manager", "trình quản lý tác vụ"],
        "settings" => &["settings", "cài đặt"],
        "control panel" => &["control", "control panel", "bảng điều khiển"],
        "calculator" => &["calc", "máy tính"],
        "snipping tool" => &["snip", "chụp màn hình"],
        "visual studio code" => &["vscode", "vs code"],
        _ if exe == "cmd.exe" => &["cmd", "command", "command prompt", "dấu nhắc lệnh"],
        _ if exe == "taskmgr.exe" => &["taskmgr", "task manager", "trình quản lý tác vụ"],
        _ if path.starts_with(r"shell:appsfolder\microsoft.windowscalculator_") => {
            &["calc", "calculator", "máy tính"]
        }
        _ => &[],
    };
    aliases.contains(&query)
}

fn rank_matches(
    query: &str,
    names: &[String],
    limit: usize,
    priority: impl Fn(usize) -> Option<u8>,
    usage: impl Fn(usize) -> u32,
    exact_alias: impl Fn(usize) -> bool,
) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    let short_query = query.chars().take(3).count() < 3;
    let minimum = if short_query { 700 } else { 500 };
    let mut v: Vec<(usize, u32, u32, u8)> = names
        .iter()
        .enumerate()
        .filter_map(|(i, name)| {
            let source = priority(i);
            // Scanned executables are searchable by full name without scoring helper binaries.
            let score = if exact_alias(i) {
                1000
            } else if source == Some(0) {
                if name.to_lowercase() != query || query.is_empty() {
                    return None;
                }
                1000
            } else {
                score_normalized(&query, name, source.is_none())?
            };
            if score != 1000 {
                match source {
                    Some(1) if short_query || score < 700 => return None,
                    Some(_) if score < minimum => return None,
                    _ => {}
                }
            }
            let source = source.unwrap_or_default();
            // App titles often start with a vendor, e.g. Google Chrome.
            let relevance = if source > 0 && (701..=800).contains(&score) {
                870 - (800 - score) / 2
            } else {
                score
            };
            Some((i, relevance, usage(i).min(65), source))
        })
        .collect();
    v.sort_by(|a, b| {
        (b.1 == 1000)
            .cmp(&(a.1 == 1000))
            .then_with(|| b.3.cmp(&a.3))
            .then_with(|| (b.1 + b.2).cmp(&(a.1 + a.2)))
            .then_with(|| names[a.0].to_lowercase().cmp(&names[b.0].to_lowercase()))
    });
    v.into_iter().take(limit).map(|(i, _, _, _)| i).collect()
}

#[cfg(test)]
#[test]
fn usage_promotes_matches_but_never_hides_an_exact_match() {
    let names = [
        "Brave Beta".into(),
        "Brave".into(),
        "Brave Nightly".into(),
        "Word".into(),
    ];
    let boost = |i| if i == 2 || i == 3 { 60 } else { 0 };
    assert_eq!(rank_apps("Brave", &names, 4, |_| 1, boost)[..2], [1, 2]);
    assert_eq!(rank_apps("Bra", &names, 4, |_| 1, boost)[0], 2);
    assert!(!rank_apps("Bra", &names, 4, |_| 1, boost).contains(&3));
}

#[cfg(test)]
#[test]
fn registered_apps_outrank_partial_matches_but_full_executable_names_work() {
    let names = ["chcon", "chmod", "Google Chrome", "ChatGPT"].map(str::to_string);
    let registered = |i| if i >= 2 { 2 } else { 0 };
    assert_eq!(rank_apps("ch", &names, 4, registered, |_| 0)[..2], [3, 2]);
    assert_eq!(
        rank_apps("ch", &names, 4, registered, |i| if i == 2 { 65 } else { 0 })[0],
        2
    );
    assert_eq!(rank_apps("chrom", &names, 4, registered, |_| 0)[0], 2);
    assert_eq!(rank_apps("chmod", &names, 4, registered, |_| 0)[0], 1);
}

#[cfg(test)]
#[test]
fn regular_apps_take_precedence_over_system_helpers_for_short_queries() {
    let names = [
        "chcon",
        "Character Map",
        "Check for Updates",
        "Google Chrome",
        "ChatGPT",
    ]
    .map(str::to_string);
    let priority = |i| [0, 1, 1, 2, 2][i];
    assert_eq!(rank_apps("ch", &names, 5, priority, |_| 0)[..2], [4, 3]);
    assert_eq!(rank_apps("character map", &names, 5, priority, |_| 0)[0], 1);
}

#[cfg(test)]
#[test]
fn app_queries_hide_helper_executables_and_weak_matches() {
    let names = [
        "Zalo",
        "ZaloExecutable",
        "Zoom Workplace",
        "7za",
        "Character Map",
        "Google Chrome",
        "7-Zip File Manager",
    ]
    .map(str::to_string);
    let priority = |i| [2, 0, 2, 0, 1, 2, 2][i];
    let find = |q| rank_apps(q, &names, 10, priority, |_| 0);
    assert_eq!(find("za"), [0]);
    assert_eq!(find("ch"), [5]);
    assert_eq!(find("7"), [6]);
    assert_eq!(find("7za"), [3]);
    assert_eq!(find("character map"), [4]);
}
#[cfg(test)]
#[test]
fn windows_app_aliases_promote_the_app_over_helpers() {
    let names = [
        "Command Prompt for vctl",
        "Command Prompt",
        "Calculator",
        "cmd",
    ]
    .map(str::to_string);
    let rank = |query: &str| {
        rank_apps_with_aliases(
            query,
            &names,
            8,
            |i| [2, 1, 2, 0][i],
            |_| 0,
            |i| i < 3 && app_alias(query, &names[i], ""),
        )
    };
    assert_eq!(rank("cmd").first(), Some(&1));
    assert_eq!(rank("command").first(), Some(&1));
    assert_eq!(rank("calc").first(), Some(&2));
    assert_eq!(rank("máy tính").first(), Some(&2));
    assert!(!app_alias("cmd", "Command Prompt for vctl", ""));
}

pub fn eval(expr: &str) -> Option<f64> {
    let s: Vec<char> = expr
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| match c {
            ',' => '.',
            '\u{00D7}' | 'x' | 'X' => '*',
            '\u{00F7}' => '/',
            c => c,
        })
        .collect();
    if s.is_empty()
        || !s.iter().any(|c| "+-*/^".contains(*c))
        || !s.iter().any(|c| c.is_ascii_digit())
    {
        return None;
    }
    if !s
        .iter()
        .all(|c| c.is_ascii_digit() || "+-*/^().".contains(*c))
    {
        return None;
    }
    let mut p = Parser { s: &s, i: 0 };
    let v = p.expr()?;
    (p.i == s.len() && v.is_finite()).then_some(v)
}

struct Parser<'a> {
    s: &'a [char],
    i: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.s.get(self.i).copied()
    }
    fn expr(&mut self) -> Option<f64> {
        let mut v = self.term()?;
        while let Some(c) = self.peek() {
            if c == '+' || c == '-' {
                self.i += 1;
                let r = self.term()?;
                v = if c == '+' { v + r } else { v - r };
            } else {
                break;
            }
        }
        Some(v)
    }
    fn term(&mut self) -> Option<f64> {
        let mut v = self.power()?;
        while let Some(c) = self.peek() {
            if c == '*' || c == '/' {
                self.i += 1;
                let r = self.power()?;
                v = if c == '*' { v * r } else { v / r };
            } else {
                break;
            }
        }
        Some(v)
    }
    fn power(&mut self) -> Option<f64> {
        let b = self.unary()?;
        if self.peek() == Some('^') {
            self.i += 1;
            let e = self.power()?;
            return Some(b.powf(e));
        }
        Some(b)
    }
    fn unary(&mut self) -> Option<f64> {
        match self.peek()? {
            '-' => {
                self.i += 1;
                Some(-self.unary()?)
            }
            '+' => {
                self.i += 1;
                self.unary()
            }
            _ => self.atom(),
        }
    }
    fn atom(&mut self) -> Option<f64> {
        if self.peek()? == '(' {
            self.i += 1;
            let v = self.expr()?;
            if self.peek()? != ')' {
                return None;
            }
            self.i += 1;
            return Some(v);
        }
        let start = self.i;
        while matches!(self.peek(), Some(c) if c.is_ascii_digit() || c == '.') {
            self.i += 1;
        }
        if start == self.i {
            return None;
        }
        self.s[start..self.i]
            .iter()
            .collect::<String>()
            .parse()
            .ok()
    }
}

pub fn format_number(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        return format!("{}", v as i64);
    }
    let s = format!("{:.10}", v);
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranking_priorities() {
        assert!(score("chrome", "Chrome").unwrap() > score("chr", "Chrome").unwrap());
        assert!(
            score("vis", "Visual Studio Code").unwrap()
                > score("studio", "Visual Studio Code").unwrap()
        );
        assert_eq!(score("vsc", "Visual Studio Code"), Some(700));
        assert!(score("xyz", "Chrome").is_none());
        assert!(score("cme", "Chrome").is_some(), "subsekuens");
    }

    #[test]
    fn rank_orders_and_limits() {
        let names: Vec<String> = ["Notepad", "Note Taker", "Calculator", "Another Note"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let r = rank("note", &names, 3);
        assert_eq!(names[r[0]], "Notepad");
        assert_eq!(r.len(), 3);
    }

    #[test]
    fn calculator() {
        assert_eq!(eval("2+3*4"), Some(14.0));
        assert_eq!(eval("(2+3)*4"), Some(20.0));
        assert_eq!(eval("-5+2"), Some(-3.0));
        assert_eq!(eval("2^3^2"), Some(512.0));
        assert_eq!(eval("10/4"), Some(2.5));
        assert_eq!(eval("1,5*2"), Some(3.0));
        assert_eq!(eval("2x3"), Some(6.0));
        assert_eq!(eval("chrome"), None);
        assert_eq!(eval("12"), None, "angka saja bukan ekspresi");
        assert_eq!(eval("2+"), None);
        assert_eq!(eval("1/0"), None);
    }

    #[test]
    fn number_format() {
        assert_eq!(format_number(14.0), "14");
        assert_eq!(format_number(2.5), "2.5");
        assert_eq!(format_number(1.0 / 3.0), "0.3333333333");
    }
}
