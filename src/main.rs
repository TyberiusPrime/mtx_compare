use flate2::read::GzDecoder;
use rayon::prelude::*;
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

// ── I/O helpers ──────────────────────────────────────────────────────────────

fn open_reader(path: &Path) -> Box<dyn BufRead> {
    let file =
        File::open(path).unwrap_or_else(|e| panic!("cannot open {}: {e}", path.display()));
    if path.extension().map_or(false, |e| e == "gz") {
        Box::new(BufReader::new(GzDecoder::new(file)))
    } else {
        Box::new(BufReader::new(file))
    }
}

fn read_tsv_col0(path: &Path, transform: Option<&Regex>) -> Vec<String> {
    open_reader(path)
        .lines()
        .map(|l| {
            let line = l.unwrap();
            let col0 = line.split('\t').next().unwrap().to_owned();
            match transform {
                Some(re) => re.replace(&col0, "").into_owned(),
                None => col0,
            }
        })
        .filter(|s| !s.is_empty())
        .collect()
}

fn read_features(path: &Path) -> Vec<String> {
    open_reader(path)
        .lines()
        .map(|l| {
            let line = l.unwrap();
            // Use first column; if it contains '|' take only the part before it.
            let col0 = line.split('\t').next().unwrap();
            col0.split('|').next().unwrap().to_owned()
        })
        .filter(|s| !s.is_empty())
        .collect()
}

// ── MTX parser ───────────────────────────────────────────────────────────────

/// Parse an MTX file.
/// CellRanger MTX is features×barcodes, so we transpose to (barcode_idx, feature_idx, value).
fn parse_mtx(path: &Path) -> (usize, usize, Vec<(usize, usize, f64)>) {
    let reader = open_reader(path);
    let mut lines = reader.lines().map(|l| l.unwrap());

    let size_line = lines
        .by_ref()
        .find(|l| !l.starts_with('%'))
        .expect("no size line in MTX");

    let parts: Vec<usize> = size_line
        .split_whitespace()
        .map(|x| x.parse().unwrap())
        .collect();
    let (nrows, ncols, nnz) = (parts[0], parts[1], parts[2]);

    let mut entries = Vec::with_capacity(nnz);
    for line in lines {
        let mut it = line.split_whitespace();
        let r: usize = it.next().unwrap().parse::<usize>().unwrap() - 1;
        let c: usize = it.next().unwrap().parse::<usize>().unwrap() - 1;
        let v: f64 = it.next().unwrap().parse().unwrap();
        entries.push((c, r, v)); // transpose
    }
    (ncols, nrows, entries)
}

fn make_index(names: &[String]) -> HashMap<&str, usize> {
    names
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), i))
        .collect()
}

// ── Sibling-file discovery ────────────────────────────────────────────────────

fn resolve_opt(base: &Path) -> Result<PathBuf, ()> {
    if base.exists() {
        return Ok(base.to_path_buf());
    }
    let gz = PathBuf::from(format!("{}.gz", base.display()));
    if gz.exists() {
        return Ok(gz);
    }
    Err(())
}

/// Derive the non-MTX stem from a matrix path (strips .gz then .mtx).
fn mtx_stem(matrix: &Path) -> String {
    let filename = matrix.file_name().unwrap_or_default().to_string_lossy();
    let s = filename.strip_suffix(".gz").unwrap_or(&filename);
    let s = s.strip_suffix(".mtx").unwrap_or(s);
    s.to_owned()
}

/// Locate a companion file next to the matrix.
/// Tries (in order): manual override, prefixed names (stem + "_" + name), plain names.
fn find_sibling(matrix: &Path, canonical_names: &[&str], override_path: Option<&Path>) -> PathBuf {
    if let Some(p) = override_path {
        return resolve_opt(p)
            .unwrap_or_else(|_| panic!("specified file not found: {}", p.display()));
    }

    let dir = matrix.parent().unwrap_or_else(|| Path::new("."));
    let stem = mtx_stem(matrix);

    // Try prefixed variants first (e.g. sample_barcodes.tsv when stem=sample_matrix)
    if !stem.is_empty() {
        for name in canonical_names {
            let p = dir.join(format!("{stem}_{name}"));
            if let Ok(r) = resolve_opt(&p) {
                return r;
            }
        }
    }

    // Fall back to plain names
    for name in canonical_names {
        let p = dir.join(name);
        if let Ok(r) = resolve_opt(&p) {
            return r;
        }
    }

    panic!(
        "cannot find any of {:?} (also tried with prefix '{stem}_') next to {}",
        canonical_names,
        matrix.display()
    );
}

/// Resolve and validate all three paths for a matrix bundle, failing early.
struct MatrixPaths {
    mtx: PathBuf,
    barcodes: PathBuf,
    features: PathBuf,
}

impl MatrixPaths {
    fn resolve(
        matrix: &Path,
        barcodes_override: Option<&Path>,
        features_override: Option<&Path>,
    ) -> Self {
        let mtx = resolve_opt(matrix)
            .unwrap_or_else(|_| panic!("matrix file not found: {}", matrix.display()));
        let barcodes = find_sibling(&mtx, &["barcodes.tsv", "barcodes.txt"], barcodes_override);
        let features = find_sibling(
            &mtx,
            &["features.tsv", "features.txt", "genes.tsv"],
            features_override,
        );
        Self { mtx, barcodes, features }
    }
}

// ── Matrix bundle ─────────────────────────────────────────────────────────────

struct Matrix {
    features: Vec<String>,
    barcodes: Vec<String>,
    entries: Vec<(usize, usize, f64)>,
}

impl Matrix {
    fn load(paths: &MatrixPaths, barcode_regex: Option<&Regex>) -> Self {
        let barcodes = read_tsv_col0(&paths.barcodes, barcode_regex);
        let features = read_features(&paths.features);
        let (_, _, entries) = parse_mtx(&paths.mtx);

        Self {
            features,
            barcodes,
            entries,
        }
    }

    fn sparse(&self) -> HashMap<(usize, usize), f64> {
        self.entries
            .iter()
            .map(|&(b, f, v)| ((b, f), v))
            .collect()
    }

    fn total(&self) -> f64 {
        self.entries.par_iter().map(|&(_, _, v)| v).sum()
    }
}

// ── main ──────────────────────────────────────────────────────────────────────

fn print_section(title: &str) {
    println!("\n─── {title} ───");
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!(
            "Usage: {} <matrix_A.mtx[.gz]> <matrix_B.mtx[.gz]> [OPTIONS]",
            args[0]
        );
        eprintln!("  barcodes/features are auto-discovered: first with the MTX stem as prefix,");
        eprintln!("  then as plain barcodes.tsv / features.tsv (+ .gz variants) in the same dir.");
        eprintln!("Options:");
        eprintln!("  --strip-a <regex>      strip regex from barcodes in A (e.g. '-1$')");
        eprintln!("  --strip-b <regex>      strip regex from barcodes in B");
        eprintln!("  --barcodes-a <file>    override barcodes file for A");
        eprintln!("  --features-a <file>    override features file for A");
        eprintln!("  --barcodes-b <file>    override barcodes file for B");
        eprintln!("  --features-b <file>    override features file for B");
        std::process::exit(1);
    }

    let mut strip_a: Option<Regex> = None;
    let mut strip_b: Option<Regex> = None;
    let mut barcodes_a: Option<PathBuf> = None;
    let mut features_a: Option<PathBuf> = None;
    let mut barcodes_b: Option<PathBuf> = None;
    let mut features_b: Option<PathBuf> = None;

    let mut i = 3;
    while i < args.len() {
        match args[i].as_str() {
            "--strip-a" => {
                i += 1;
                strip_a = Some(Regex::new(&args[i]).expect("bad --strip-a regex"));
            }
            "--strip-b" => {
                i += 1;
                strip_b = Some(Regex::new(&args[i]).expect("bad --strip-b regex"));
            }
            "--barcodes-a" => { i += 1; barcodes_a = Some(PathBuf::from(&args[i])); }
            "--features-a" => { i += 1; features_a = Some(PathBuf::from(&args[i])); }
            "--barcodes-b" => { i += 1; barcodes_b = Some(PathBuf::from(&args[i])); }
            "--features-b" => { i += 1; features_b = Some(PathBuf::from(&args[i])); }
            other => eprintln!("warning: unknown argument {other}"),
        }
        i += 1;
    }

    // Resolve all paths before any reading — fail early on missing files.
    let paths_a = MatrixPaths::resolve(
        Path::new(&args[1]),
        barcodes_a.as_deref(),
        features_a.as_deref(),
    );
    let paths_b = MatrixPaths::resolve(
        Path::new(&args[2]),
        barcodes_b.as_deref(),
        features_b.as_deref(),
    );

    let a = Matrix::load(&paths_a, strip_a.as_ref());
    let b = Matrix::load(&paths_b, strip_b.as_ref());

    // ── Overview ──────────────────────────────────────────────────────────────
    print_section("Overview");

    let a_feature_idx = make_index(&a.features);
    let b_feature_idx = make_index(&b.features);
    let a_barcode_idx = make_index(&a.barcodes);
    let b_barcode_idx = make_index(&b.barcodes);

    let a_barcode_set: HashSet<&str> = a.barcodes.iter().map(|s| s.as_str()).collect();
    let b_barcode_set: HashSet<&str> = b.barcodes.iter().map(|s| s.as_str()).collect();

    let feature_overlap = a
        .features
        .par_iter()
        .filter(|f| b_feature_idx.contains_key(f.as_str()))
        .count();
    let barcode_overlap_a_b = a
        .barcodes
        .par_iter()
        .filter(|bc| b_barcode_set.contains(bc.as_str()))
        .count();
    let barcode_overlap_b_a = b
        .barcodes
        .par_iter()
        .filter(|bc| a_barcode_set.contains(bc.as_str()))
        .count();

    println!(
        "{:<30} A={:>8}  B={:>8}  overlap={:>8}",
        "Features",
        a.features.len(),
        b.features.len(),
        feature_overlap
    );
    println!(
        "{:<30} A={:>8}  B={:>8}  A∩B={:>5} B∩A={:>5}",
        "Barcodes",
        a.barcodes.len(),
        b.barcodes.len(),
        barcode_overlap_a_b,
        barcode_overlap_b_a
    );
    println!(
        "{:<30} A={:>12.0}  B={:>12.0}",
        "Total counts",
        a.total(),
        b.total()
    );

    // ── Barcodes in B absent from A ───────────────────────────────────────────
    print_section("Barcodes in B not present in A");

    let b_cell_totals: HashMap<usize, f64> =
        b.entries
            .iter()
            .fold(HashMap::new(), |mut acc, &(bii, _, v)| {
                *acc.entry(bii).or_insert(0.0) += v;
                acc
            });

    let missing_in_a: Vec<&str> = b
        .barcodes
        .iter()
        .filter(|bc| !a_barcode_set.contains(bc.as_str()))
        .map(|s| s.as_str())
        .collect();

    println!("  Count: {}", missing_in_a.len());
    let mut shown = 0;
    for bc in &missing_in_a {
        if shown >= 20 {
            println!("  ... (truncated)");
            break;
        }
        let bii = b_barcode_idx[*bc];
        let total = b_cell_totals.get(&bii).copied().unwrap_or(0.0);
        if total > 0.0 {
            println!("  {bc}  (B total = {total:.0})");
            shown += 1;
        }
    }

    // ── Entry-level comparison ────────────────────────────────────────────────
    print_section("Entry comparison (B-driven)");

    let a_sparse = a.sparse();
    let b_sparse = b.sparse();

    let (ok, mm, abs_delta, neg, pos, max_delta) = b
        .entries
        .par_iter()
        .fold(
            || (0usize, 0usize, 0.0f64, 0usize, 0usize, 0.0f64),
            |(mut ok, mut mm, mut abs_d, mut neg, mut pos, mut max_d),
             &(b_bii, b_fii, b_val)| {
                let feature = &b.features[b_fii];
                let barcode = &b.barcodes[b_bii];
                let a_fii = match a_feature_idx.get(feature.as_str()) {
                    Some(&i) => i,
                    None => return (ok, mm, abs_d, neg, pos, max_d),
                };
                let a_bii = match a_barcode_idx.get(barcode.as_str()) {
                    Some(&i) => i,
                    None => return (ok, mm, abs_d, neg, pos, max_d),
                };
                let a_val = a_sparse.get(&(a_bii, a_fii)).copied().unwrap_or(0.0);
                if a_val == b_val {
                    ok += 1;
                } else {
                    mm += 1;
                    let d = (a_val - b_val).abs();
                    abs_d += d;
                    if a_val > b_val {
                        pos += 1;
                    } else {
                        neg += 1;
                    }
                    if d > max_d {
                        max_d = d;
                    }
                }
                (ok, mm, abs_d, neg, pos, max_d)
            },
        )
        .reduce(
            || (0, 0, 0.0, 0, 0, 0.0),
            |a, b| {
                (
                    a.0 + b.0,
                    a.1 + b.1,
                    a.2 + b.2,
                    a.3 + b.3,
                    a.4 + b.4,
                    a.5.max(b.5),
                )
            },
        );

    println!(
        "  Matched entries (B entries with both keys in A): {}",
        ok + mm
    );
    println!("  Exact matches:    {ok}");
    println!("  Mismatches:       {mm}");
    if mm > 0 {
        println!("  Max |delta|:      {max_delta}");
        println!("  Abs delta sum:    {abs_delta:.0}");
        println!("  A > B:            {pos}");
        println!("  A < B:            {neg}");
    }

    // ── A-only non-zeros ──────────────────────────────────────────────────────
    print_section("A-only non-zeros (A>0 where B=0, shared keys)");

    let mut a_only: Vec<String> = a
        .entries
        .par_iter()
        .filter_map(|&(a_bii, a_fii, a_val)| {
            if a_val == 0.0 {
                return None;
            }
            let barcode = &a.barcodes[a_bii];
            let feature = &a.features[a_fii];
            let b_fii = b_feature_idx.get(feature.as_str()).copied()?;
            let b_bii = b_barcode_idx.get(barcode.as_str()).copied()?;
            if b_sparse.contains_key(&(b_bii, b_fii)) {
                None
            } else {
                Some(format!("  {feature}  {barcode}  A={a_val}"))
            }
        })
        .collect();
    a_only.sort_unstable();
    println!("  Count: {}", a_only.len());
    for msg in a_only.iter().take(50) {
        println!("{msg}");
    }
    if a_only.len() > 50 {
        println!("  ... ({} more)", a_only.len() - 50);
    }

    // ── Worst mismatches (sequential, diagnostic) ──────────────────────────────
    if mm > 0 {
        print_section("Worst mismatches (sample)");

        let a_cell_totals: HashMap<usize, f64> =
            a.entries
                .iter()
                .fold(HashMap::new(), |mut acc, &(bii, _, v)| {
                    *acc.entry(bii).or_insert(0.0) += v;
                    acc
                });

        let mut diag_max = 0.0f64;
        for &(b_bii, b_fii, b_val) in &b.entries {
            let feature = &b.features[b_fii];
            let barcode = &b.barcodes[b_bii];
            let a_fii = match a_feature_idx.get(feature.as_str()) {
                Some(&i) => i,
                None => continue,
            };
            let a_bii = match a_barcode_idx.get(barcode.as_str()) {
                Some(&i) => i,
                None => continue,
            };
            let a_val = a_sparse.get(&(a_bii, a_fii)).copied().unwrap_or(0.0);
            if a_val == b_val {
                continue;
            }
            let d = (a_val - b_val).abs();
            if d > diag_max {
                diag_max = d;
                let cell_total = a_cell_totals.get(&a_bii).copied().unwrap_or(0.0);
                println!(
                    "  new max Δ={:.0}  {feature}  {barcode}  A={a_val}  B={b_val}  A_cell_total={cell_total:.0}",
                    a_val - b_val
                );
            }
        }
    }
}
