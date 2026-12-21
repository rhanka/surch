//! Micro-benchmark for `PatternReplaceCharFilter` on deces-shaped name strings.
//! Compares `captures_iter` (old slow path), `find_iter` (fast path), and
//! `regex::Regex::replace_all`, while asserting byte-identical output and
//! `OffsetCorrection` across all inputs.

use std::hint::black_box;
use std::time::Instant;

use regex::Regex;
use surch_analysis::char_filter::{translate_java_regex, JavaRegexFlags, PatternReplaceCharFilter};

const DEC_PATTERN: &str = r"[^\p{L}\d]";
const DEC_REPLACEMENT: &str = " ";

const SAMPLE_INPUTS: &[&str] = &[
    "JEAN-PIERRE D’ARC",
    "SAINT-ÉTIENNE-DU-ROUVRAY",
    "MARIE-CLAIRE DE LA FONTAINE",
    "L’HAŸ-LES-ROSES",
    "D'ALEMBERT-VALLÉE 2ÈME",
    "FRANÇOIS-XAVIER BOULANGER-MÉTAYER",
    "AIX-EN-PROVENCE",
    "CLERMONT-FERRAND (PUY-DE-DÔME)",
    "MARTIN",
    "BERNARD-DUPONT",
    "1942-07-14",
    "SÈTE, HÉRAULT ٣2",
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct RefOffsetCorrection {
    offsets: Vec<usize>,
    diffs: Vec<isize>,
}

impl RefOffsetCorrection {
    fn add(&mut self, offset: usize, cumulative: isize) {
        if self.offsets.last() == Some(&offset) {
            if let Some(last) = self.diffs.last_mut() {
                *last = cumulative;
            }
            return;
        }
        self.offsets.push(offset);
        self.diffs.push(cumulative);
    }

    fn correct(&self, offset: usize) -> usize {
        let index = self.offsets.partition_point(|&recorded| recorded <= offset);
        if index == 0 {
            return offset;
        }
        let corrected = offset as isize + self.diffs[index - 1];
        corrected.max(0) as usize
    }
}

fn filter_captures_iter(
    regex: &Regex,
    replacement: &str,
    input: &str,
) -> (String, RefOffsetCorrection) {
    let mut output = String::with_capacity(input.len());
    let mut correction = RefOffsetCorrection::default();
    let mut cumulative: isize = 0;
    let mut last_end = 0_usize;
    for captures in regex.captures_iter(input) {
        let whole = captures.get(0).expect("group 0 always exists");
        output.push_str(&input[last_end..whole.start()]);
        let before = output.len();
        captures.expand(replacement, &mut output);
        let replacement_len = output.len() - before;
        let group_len = whole.end() - whole.start();
        if replacement_len < group_len {
            cumulative += (group_len - replacement_len) as isize;
            correction.add(before + replacement_len, cumulative);
        } else {
            for extra in group_len..replacement_len {
                cumulative -= 1;
                correction.add(before + extra, cumulative);
            }
        }
        last_end = whole.end();
    }
    output.push_str(&input[last_end..]);
    (output, correction)
}

fn filter_find_iter(
    regex: &Regex,
    replacement: &str,
    input: &str,
) -> (String, RefOffsetCorrection) {
    let mut output = String::with_capacity(input.len());
    let mut correction = RefOffsetCorrection::default();
    let mut cumulative: isize = 0;
    let mut last_end = 0_usize;
    for whole in regex.find_iter(input) {
        output.push_str(&input[last_end..whole.start()]);
        let before = output.len();
        output.push_str(replacement);
        let replacement_len = output.len() - before;
        let group_len = whole.end() - whole.start();
        if replacement_len < group_len {
            cumulative += (group_len - replacement_len) as isize;
            correction.add(before + replacement_len, cumulative);
        } else {
            for extra in group_len..replacement_len {
                cumulative -= 1;
                correction.add(before + extra, cumulative);
            }
        }
        last_end = whole.end();
    }
    output.push_str(&input[last_end..]);
    (output, correction)
}

fn run_bench<F>(label: &str, iterations: usize, total_bytes_per_iter: usize, mut f: F) -> f64
where
    F: FnMut(&str) -> usize,
{
    // Warmup
    for _ in 0..(iterations / 10).max(1) {
        for input in SAMPLE_INPUTS {
            black_box(f(black_box(input)));
        }
    }
    let started = Instant::now();
    let mut checksum = 0usize;
    for _ in 0..iterations {
        for input in SAMPLE_INPUTS {
            checksum = checksum.wrapping_add(f(black_box(input)));
        }
    }
    let elapsed = started.elapsed();
    black_box(checksum);
    let ops = (iterations * SAMPLE_INPUTS.len()) as f64;
    let ns_per_op = elapsed.as_nanos() as f64 / ops;
    let mb_per_s =
        ((iterations * total_bytes_per_iter) as f64 / (1024.0 * 1024.0)) / elapsed.as_secs_f64();
    println!(
        "{label:<36} {ns_per_op:>9.1} ns/op  {mb_per_s:>8.2} MiB/s  ({:.3} s)",
        elapsed.as_secs_f64()
    );
    ns_per_op
}

fn main() {
    let translated =
        translate_java_regex(DEC_PATTERN, JavaRegexFlags::default()).expect("valid regex");
    let regex = Regex::new(&translated).expect("regex compiles");
    let filter =
        PatternReplaceCharFilter::new(DEC_PATTERN, DEC_REPLACEMENT, "").expect("filter builds");

    // Correctness check: identical text and offset correction for all inputs.
    for input in SAMPLE_INPUTS {
        let (cap_text, cap_corr) = filter_captures_iter(&regex, DEC_REPLACEMENT, input);
        let (find_text, find_corr) = filter_find_iter(&regex, DEC_REPLACEMENT, input);
        let (flt_text, flt_corr) = filter.filter(input);
        let rep_text = regex.replace_all(input, DEC_REPLACEMENT);

        assert_eq!(
            cap_text, find_text,
            "captures vs find mismatch on {input:?}"
        );
        assert_eq!(
            cap_text, flt_text,
            "captures vs filter mismatch on {input:?}"
        );
        assert_eq!(
            cap_text,
            rep_text.as_ref(),
            "captures vs replace_all mismatch on {input:?}"
        );
        assert_eq!(cap_corr, find_corr, "offset map mismatch on {input:?}");
        for off in 0..=cap_text.len() {
            assert_eq!(
                cap_corr.correct(off),
                flt_corr.correct(off),
                "correct({off}) mismatch on {input:?}"
            );
        }
    }

    let iterations = 50_000usize;
    let total_bytes_per_iter: usize = SAMPLE_INPUTS.iter().map(|s| s.len()).sum();
    println!(
        "char_filter_bench: pattern={DEC_PATTERN:?} -> {translated:?}, replacement={DEC_REPLACEMENT:?}, {} inputs x {iterations} iters",
        SAMPLE_INPUTS.len()
    );

    let cap_ns = run_bench(
        "captures_iter (baseline ref)",
        iterations,
        total_bytes_per_iter,
        |s| {
            let (t, c) = filter_captures_iter(&regex, DEC_REPLACEMENT, s);
            t.len() + c.correct(t.len())
        },
    );
    let find_ns = run_bench(
        "find_iter (fast path ref)",
        iterations,
        total_bytes_per_iter,
        |s| {
            let (t, c) = filter_find_iter(&regex, DEC_REPLACEMENT, s);
            t.len() + c.correct(t.len())
        },
    );
    let rep_ns = run_bench(
        "regex::replace_all (no offsets)",
        iterations,
        total_bytes_per_iter,
        |s| regex.replace_all(s, DEC_REPLACEMENT).len(),
    );
    let prod_ns = run_bench(
        "PatternReplaceCharFilter::filter",
        iterations,
        total_bytes_per_iter,
        |s| {
            let (t, c) = filter.filter(s);
            t.len() + c.correct(t.len())
        },
    );

    println!(
        "ratios: captures/find={:.2}x  captures/prod={:.2}x  prod/find={:.2}x  captures/replace_all={:.2}x",
        cap_ns / find_ns,
        cap_ns / prod_ns,
        prod_ns / find_ns,
        cap_ns / rep_ns,
    );
}
