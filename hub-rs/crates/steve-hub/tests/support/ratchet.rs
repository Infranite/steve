//! One-way count inventories shared by source guards: growth and new keys always fail;
//! reductions pass without touching the baseline and can be tightened on `main` with
//! `STEVE_GUARD_BLESS=1`.
use std::{collections::BTreeMap, io::Write, path::Path};
pub type Counts = BTreeMap<Vec<String>, usize>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Check,
    Bless,
    Init,
}

impl Mode {
    pub fn from_switches(bless: Option<&str>, init: Option<&str>) -> Self {
        match (bless == Some("1"), init == Some("1")) {
            (true, true) => panic!("choose STEVE_GUARD_BLESS or STEVE_GUARD_INIT, not both"),
            (true, false) => Self::Bless,
            (false, true) => Self::Init,
            (false, false) => Self::Check,
        }
    }
}

pub fn mode() -> Mode {
    Mode::from_switches(
        std::env::var("STEVE_GUARD_BLESS").ok().as_deref(),
        std::env::var("STEVE_GUARD_INIT").ok().as_deref(),
    )
}

pub fn growth(now: &Counts, listed: &Counts) -> Vec<String> {
    now.iter()
        .filter(|(k, n)| **n > listed.get(*k).copied().unwrap_or(0))
        .map(|(k, n)| {
            format!(
                "{}: {n} (listed {})",
                k.join(" "),
                listed.get(k).copied().unwrap_or(0)
            )
        })
        .collect()
}

pub fn growth_with(
    now: &Counts,
    listed: &Counts,
    help: &str,
    label: impl Fn(&[String]) -> String,
) -> Vec<String> {
    now.iter()
        .filter_map(|(key, &actual)| {
            let old = listed.get(key).copied().unwrap_or(0);
            (actual > old).then(|| format!("{}: found {actual}, listed {old}; {help}", label(key)))
        })
        .collect()
}

pub fn reductions(now: &Counts, listed: &Counts) -> Vec<String> {
    listed
        .iter()
        .filter_map(|(key, &old)| {
            let actual = now.get(key).copied().unwrap_or(0);
            (actual < old).then(|| format!("{}: found {actual}, listed {old}", key.join(" ")))
        })
        .collect()
}

pub fn read(file: &Path, columns: usize) -> Counts {
    let mut out = Counts::new();
    for line in std::fs::read_to_string(file)
        .unwrap_or_else(|e| panic!("{}: {e}", file.display()))
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
    {
        let fields: Vec<_> = line.split('\t').collect();
        assert_eq!(fields.len(), columns + 1, "bad count row: {line}");
        assert!(
            fields[..columns].iter().all(|s| !s.is_empty()),
            "empty key: {line}"
        );
        let count: usize = fields[columns].parse().expect("count");
        let key = fields[..columns].iter().map(|s| (*s).to_owned()).collect();
        assert!(
            count > 0 && out.insert(key, count).is_none(),
            "duplicate or zero count row: {line}"
        );
    }
    out
}

pub fn check(now: Counts, file: &Path, columns: usize, header: &str, help: &str) {
    check_at(now, file, columns, header, help, mode());
}

pub fn check_at(now: Counts, file: &Path, columns: usize, header: &str, help: &str, mode: Mode) {
    assert!(
        now.iter().all(|(k, n)| k.len() == columns
            && *n > 0
            && !k[0].starts_with('#')
            && k.iter()
                .all(|s| !s.is_empty() && !s.contains(['\t', '\n', '\r']))),
        "invalid inventory"
    );
    let listed = if mode == Mode::Init {
        assert!(
            !file.exists(),
            "inventory already exists: {}; INIT cannot overwrite it",
            file.display()
        );
        Counts::new()
    } else {
        assert!(
            file.exists(),
            "missing inventory {}; initialize explicitly with STEVE_GUARD_INIT=1",
            file.display()
        );
        read(file, columns)
    };
    if mode != Mode::Check {
        if mode == Mode::Bless {
            let additions = growth(&now, &listed);
            assert!(
                additions.is_empty(),
                "inventory can only shrink, even with BLESS:\n{}",
                additions.join("\n")
            );
        }
        let mut text = header.to_owned();
        for (key, count) in now {
            text.push_str(&format!("{}\t{count}\n", key.join("\t")));
        }
        // BLESS cannot recreate a deleted baseline; INIT cannot race to overwrite one.
        let mut options = std::fs::OpenOptions::new();
        options.write(true);
        if mode == Mode::Init {
            options.create_new(true);
        } else {
            options.truncate(true);
        }
        options
            .open(file)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    } else {
        let problems = growth_with(&now, &listed, help, |key| key.join(" "));
        assert!(
            problems.is_empty(),
            "source guard {}:\n{}",
            file.display(),
            problems.join("\n")
        );
        let shrunk = reductions(&now, &listed);
        if !shrunk.is_empty() {
            eprintln!(
                "source guard {}: {} entry/entries below baseline (run STEVE_GUARD_BLESS=1 on main to tighten)",
                file.display(),
                shrunk.len()
            );
        }
    }
}
