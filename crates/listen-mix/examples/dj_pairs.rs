//! Bench for the DJ join rules: replays song pairs from an analysis store copy through the planner and
//! the check ([`listen_mix::verify::plan_verified`]) and counts beat-matched joins against fallbacks
//! (echo-out, cut, fade), once with the normal rules and once with the wider Album Play rules
//! ([`listen_mix::plan::PlanCtx::wide`]). With `--sets N` it also deals N random five-song DJ sets from the
//! same songs and counts the joins the normal rules can beat-match in the order dealt and in
//! [`listen_mix::order_picks`] order.
//!
//! ```sh
//! cargo run --release -p listen-mix --example dj_pairs -- <analysis dir with v1/> <pairs.tsv> [--sets 200]
//! ```
//!
//! `pairs.tsv`: one pair per line, `<out song id>\t<in song id>[\t<label>]`. The store is only read.
//! `--dump <dir>` also writes `<dir>/pairs.jsonl` (both records and the kind each rule set chose, as
//! `{"out", "in", "normal", "wide"}`) and `<dir>/settings.json` for the phone's lab (`dj_wide` mode), which
//! plans the same pairs through `planMixVerified` and compares.

use listen_core::analysis::{Features, FlowFeatures, TrackAnalysis};
use listen_core::model::{ServerId, Song, SourceKind};
use listen_core::settings::Mixing;
use listen_mix::plan::{Kind, PlanCtx, SHORT_BLEND_OVER_VOCALS, TransitionPlan};
use listen_mix::score::FlowCtx;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

fn load(dir: &Path, wanted: &HashSet<String>) -> HashMap<String, TrackAnalysis> {
    let mut best: HashMap<String, TrackAnalysis> = HashMap::new();
    let root = dir.join("v1");
    let Ok(machines) = std::fs::read_dir(&root) else { panic!("no {}", root.display()) };
    for m in machines.flatten() {
        let Ok(files) = std::fs::read_dir(m.path()) else { continue };
        for f in files.flatten() {
            if f.path().extension().is_none_or(|e| e != "jsonl") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(f.path()) else { continue };
            for line in text.lines() {
                let Ok(r) = serde_json::from_str::<TrackAnalysis>(line) else { continue };
                if !wanted.contains(&r.song_id) {
                    continue;
                }
                if best.get(&r.song_id).is_none_or(|b| r.better_than(b)) {
                    best.insert(r.song_id.clone(), r);
                }
            }
        }
    }
    best
}

fn label(p: &TransitionPlan) -> &'static str {
    match p.kind {
        Kind::BeatBlend { .. } => "beat blend",
        Kind::ShortBlend { .. } if p.reason.contains(SHORT_BLEND_OVER_VOCALS) => "short blend over vocals",
        Kind::ShortBlend { .. } => "short blend",
        Kind::FilterOut { .. } => "filter-out",
        Kind::EchoOut { .. } => "echo-out",
        Kind::Cut => "cut",
        Kind::Fade { .. } => "fade",
        Kind::Gapless => "gapless",
    }
}

/// Beat-matched: what the planner's log calls a join (everything but an echo-out, cut, fade or gapless).
fn matched(p: &TransitionPlan) -> bool {
    matches!(p.kind, Kind::BeatBlend { .. } | Kind::ShortBlend { .. } | Kind::FilterOut { .. })
}

fn join(out: &Features, inn: &Features, s: &Mixing, wide: bool) -> TransitionPlan {
    let ctx = PlanCtx {
        settings: s,
        out_position_s: 30.0,
        voice_break: None,
        out_genres: &[],
        in_genres: &[],
        no_echo: false,
        wide,
    };
    listen_mix::verify::plan_verified(out, inn, &ctx, (0.0, 0.0)).plan
}

/// Small deterministic generator (xorshift) so the sets are the same on every run.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (Some(dir), Some(pairs_file)) = (args.get(1), args.get(2)) else {
        eprintln!("usage: dj_pairs <analysis dir> <pairs.tsv> [--sets N]");
        std::process::exit(2);
    };
    let sets: usize =
        args.iter().position(|a| a == "--sets").and_then(|i| args.get(i + 1)?.parse().ok()).unwrap_or(0);
    let dump: Option<std::path::PathBuf> =
        args.iter().position(|a| a == "--dump").and_then(|i| args.get(i + 1)).map(Into::into);
    let mut dumped = String::new();
    let text = std::fs::read_to_string(pairs_file).expect("pairs file");
    let pairs: Vec<(String, String, String)> = text
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let mut f = l.split('\t');
            Some((f.next()?.to_string(), f.next()?.to_string(), f.next().unwrap_or("all").to_string()))
        })
        .collect();
    let wanted: HashSet<String> = pairs.iter().flat_map(|(a, b, _)| [a.clone(), b.clone()]).collect();
    let store = load(Path::new(dir), &wanted);
    let s = Mixing::default();
    let feat = |id: &str| store.get(id).and_then(|r| r.features());

    // (label, rules) → kind → count
    let mut table: BTreeMap<(String, &str), BTreeMap<&str, usize>> = BTreeMap::new();
    let mut moved: Vec<String> = Vec::new();
    let mut missing = 0;
    for (a, b, group) in &pairs {
        let (Some(fa), Some(fb)) = (feat(a), feat(b)) else {
            missing += 1;
            continue;
        };
        let normal = join(fa, fb, &s, false);
        let wide = join(fa, fb, &s, true);
        for (rules, p) in [("normal", &normal), ("wide", &wide)] {
            for g in [group.as_str(), "all"] {
                *table.entry((g.to_string(), rules)).or_default().entry(label(p)).or_default() += 1;
            }
        }
        if dump.is_some() {
            let kind = |p: &TransitionPlan| match serde_json::to_value(p.kind).unwrap_or_default() {
                serde_json::Value::Object(m) => m.keys().next().cloned().unwrap_or_default(),
                v => v.as_str().unwrap_or_default().to_string(),
            };
            let row = serde_json::json!({"out": store[a], "in": store[b], "normal": kind(&normal), "wide": kind(&wide)});
            dumped.push_str(&row.to_string());
            dumped.push('\n');
        }
        if label(&normal) != label(&wide) {
            moved.push(format!("  {a} → {b}: {} → {} ({})", label(&normal), label(&wide), wide.reason));
        }
    }
    println!("pairs: {} ({missing} without analysis on one side)", pairs.len());
    if let Some(dir) = &dump {
        std::fs::create_dir_all(dir).expect("dump dir");
        std::fs::write(dir.join("pairs.jsonl"), &dumped).expect("pairs.jsonl");
        std::fs::write(dir.join("settings.json"), serde_json::to_string(&s).expect("settings"))
            .expect("settings.json");
    }
    let mut groups: Vec<&String> = table.keys().map(|(g, _)| g).collect();
    groups.dedup();
    for g in groups {
        for rules in ["normal", "wide"] {
            let Some(kinds) = table.get(&(g.clone(), rules)) else { continue };
            let total: usize = kinds.values().sum();
            let blended: usize = kinds
                .iter()
                .filter(|(k, _)| {
                    matches!(**k, "beat blend" | "short blend" | "short blend over vocals" | "filter-out")
                })
                .map(|(_, n)| n)
                .sum();
            println!(
                "{g:>8} {rules:>6}: {blended}/{total} beat-matched, {} fallback  {kinds:?}",
                total - blended
            );
        }
    }
    println!("changed by the wide rules:");
    for m in &moved {
        println!("{m}");
    }

    if sets == 0 {
        return;
    }
    // DJ sets: an anchor song and five picks dealt from the songs of the pairs.
    let ids: Vec<&String> = {
        let mut v: Vec<&String> = store.keys().filter(|id| feat(id).is_some()).collect();
        v.sort();
        v
    };
    let song = |id: &str| Song::new(id, ServerId("bench".into()), SourceKind::Subsonic, id);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let (mut given_ok, mut flow_ok, mut joins) = (0usize, 0usize, 0usize);
    let (mut given_gate, mut flow_gate) = (0usize, 0usize);
    let gate = |a: &FlowFeatures, b: &FlowFeatures| {
        listen_mix::score::tempo_blends(a, b) != Some(false) && !listen_mix::score::vocals_meet(a, b)
    };
    for _ in 0..sets {
        let mut chosen: Vec<&String> = Vec::new();
        while chosen.len() < 6 {
            let id = ids[rng.below(ids.len())];
            if !chosen.contains(&id) {
                chosen.push(id);
            }
        }
        let anchor = chosen[0];
        let picks: Vec<(Song, Option<FlowFeatures>)> =
            chosen[1..].iter().map(|id| (song(id), feat(id).map(FlowFeatures::of))).collect();
        let here = feat(anchor).map(FlowFeatures::of);
        let order =
            listen_mix::order_picks((&song(anchor), here.as_ref()), &picks, false, &FlowCtx::default());
        for (o, ok, g) in [
            ((0..picks.len()).collect::<Vec<_>>(), &mut given_ok, &mut given_gate),
            (order, &mut flow_ok, &mut flow_gate),
        ] {
            let chain: Vec<&str> =
                std::iter::once(anchor.as_str()).chain(o.iter().map(|&i| chosen[i + 1].as_str())).collect();
            for w in chain.windows(2) {
                let (fa, fb) = (feat(w[0]).unwrap(), feat(w[1]).unwrap());
                *ok += usize::from(matched(&join(fa, fb, &s, false)));
                *g += usize::from(gate(&FlowFeatures::of(fa), &FlowFeatures::of(fb)));
            }
        }
        joins += picks.len();
    }
    println!(
        "sets: {sets} × 5 picks from {} songs: beat-matched joins {given_ok}/{joins} in the order dealt, {flow_ok}/{joins} in flow order (within 6 % and sung edges apart: {given_gate} → {flow_gate})",
        ids.len()
    );
}
