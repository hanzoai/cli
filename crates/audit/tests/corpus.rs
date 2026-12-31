//! Profile and contamination on generated item sets.

mod seed;

use audit::corpus::{profile, Options};
use audit::items::Fields;
use audit::overlap::{Distinct, Index};
use audit::{near, ngram};
use seed::{sentence, Scratch, Seed};

fn texts(seed: &mut Seed, count: usize, words: usize) -> Vec<String> {
    (0..count).map(|_| sentence(seed, words, 5000)).collect()
}

#[test]
fn self_contamination_is_one_and_disjoint_is_zero() {
    let dir = Scratch::new("overlap");
    let mut seed = Seed::new(10);
    let mut set = texts(&mut seed, 200, 30);
    set.push("too short".into());
    let own = dir.jsonl("own.jsonl", &set);
    let other: Vec<String> = texts(&mut seed, 200, 30)
        .iter()
        .map(|t| t.replace('w', "z"))
        .collect();
    let other = dir.jsonl("other.jsonl", &other);
    let index = Index::build(&own, &Fields::default(), &[13, 8], Distinct::default()).unwrap();

    let same = index.scan(&own, &Fields::default(), 5).unwrap();
    assert_eq!(same.rows_hit, 201);
    assert_eq!(same.rate, 1.0);
    assert_eq!(same.prompts_exact.items, 201);
    for gram in &same.ngrams {
        assert_eq!(gram.mean, 1.0);
        assert_eq!(gram.levels.last().unwrap().items, 201);
        assert_eq!((gram.too_short, gram.rows_hit), (1, 201));
    }

    let disjoint = index.scan(&other, &Fields::default(), 5).unwrap();
    assert_eq!(disjoint.rows_hit, 0);
    assert_eq!(disjoint.prompts_exact.items, 0);
    for gram in &disjoint.ngrams {
        assert_eq!((gram.mean, gram.rows_hit), (0.0, 0));
    }
}

#[test]
fn partial_overlap_and_exact_answers() {
    let dir = Scratch::new("partial");
    let mut seed = Seed::new(11);
    let shared = sentence(&mut seed, 14, 5000);
    let tail = sentence(&mut seed, 14, 5000);
    let body = format!(
        "{{\"id\":\"half\",\"text\":\"{shared} {tail}\",\"answer\":\"Forty two!\"}}\n\
         {{\"id\":\"free\",\"text\":\"{}\",\"answer\":\"seven\"}}\n",
        sentence(&mut seed, 20, 5000)
    );
    let set = dir.write("set.jsonl", &body);
    let body = format!("{{\"body\":\"Lead. {shared}. End\",\"answer\":\"forty TWO\"}}\n");
    let reference = dir.write("ref.jsonl", &body);
    let index = Index::build(&set, &Fields::default(), &[13], Distinct::default()).unwrap();
    let fields = Fields {
        text: "body".into(),
        ..Fields::default()
    };
    let m = index.scan(&reference, &fields, 5).unwrap();
    // 28 words hold 16 runs of 13; the first 14 words hold 2 of them.
    assert_eq!(m.ngrams[0].top[0].overlap, 2.0 / 16.0);
    assert_eq!((m.rows_hit, m.prompts_exact.items), (1, 0));
    assert_eq!(m.answers.of, 2);
    assert_eq!(m.answers.prompt_with_answer.ids, ["half"]);
    // Read with the wrong text column, every row is invalid: the count says so.
    let wrong = index.scan(&reference, &Fields::default(), 5).unwrap();
    assert_eq!((wrong.source.rows, wrong.source.invalid), (1, 1));
    let empty = dir.write("empty.jsonl", "");
    let err = index.scan(&empty, &Fields::default(), 5).unwrap_err();
    assert!(err.starts_with("not measured"), "{err}");
}

#[test]
fn duplicates_do_not_depend_on_order() {
    let dir = Scratch::new("order");
    let mut seed = Seed::new(12);
    let mut set = texts(&mut seed, 300, 25);
    for i in 0..40 {
        let copy = set[i].to_uppercase() + " !";
        set.push(copy);
    }
    for i in 40..70 {
        let edited = format!("{} extra", set[i]);
        set.push(edited);
    }
    let run = |set: &[String]| {
        let path = dir.jsonl("set.jsonl", set);
        let p = profile(&path, &Fields::default(), &Options::default()).unwrap();
        let near = p.near.unwrap().duplicates;
        let hashes: Vec<String> = p.exact.examples.iter().map(|g| g.hash.clone()).collect();
        (
            p.exact.groups,
            p.exact.redundant,
            hashes,
            near.groups,
            near.redundant,
        )
    };
    let first = run(&set);
    assert_eq!((first.0, first.1, first.3, first.4), (40, 40, 30, 30));
    for i in (1..set.len()).rev() {
        set.swap(i, seed.below(i + 1));
    }
    assert_eq!(run(&set), first);
}

#[test]
fn minhash_recall_at_point_eight() {
    let mut seed = Seed::new(13);
    let (mut index, mut sets) = (near::Index::new(), std::collections::HashMap::new());
    let pairs = 2000u32;
    for pair in 0..pairs {
        // 94 words give 90 shingles; keeping the first 80 and renewing 10 gives J = 0.8.
        let base: Vec<String> = sentence(&mut seed, 94, 1 << 30)
            .split(' ')
            .map(str::to_string)
            .collect();
        let mut edited = base.clone();
        for word in edited.iter_mut().skip(84) {
            *word = format!("x{}", seed.next());
        }
        for (side, words) in [base, edited].into_iter().enumerate() {
            let id = 2 * pair + side as u32;
            let set = near::shingles(&ngram::words(&words.join(" ")));
            index.add(id, &set);
            sets.insert(id, set);
        }
        assert_eq!(
            near::jaccard(&sets[&(2 * pair)], &sets[&(2 * pair + 1)]),
            0.8
        );
    }
    let (clusters, capped) = near::cluster(&index.buckets(), &sets, 0.8);
    let found = clusters
        .iter()
        .filter(|c| c.len() == 2 && c[0] % 2 == 0 && c[1] == c[0] + 1)
        .count();
    assert_eq!(capped, 0);
    assert_eq!(found, clusters.len(), "no false pairs");
    assert!(
        found as f64 / f64::from(pairs) > 0.95,
        "recall {found}/{pairs}"
    );
}

#[test]
fn profile_counts_labels_lengths_and_invalid_rows() {
    let dir = Scratch::new("profile");
    let mut body = String::new();
    for i in 0..30 {
        let label = ["a", "a", "b"][i % 3];
        body += &format!("{{\"text\":\"item number {i}\",\"label\":\"{label}\"}}\n");
    }
    body += "{\"text\":\"another\",\"label\":\"c\"}\n\n";
    body += "not json\n{\"other\":1}\n";
    let path = dir.write("set.jsonl", &body);
    let p = profile(&path, &Fields::default(), &Options::default()).unwrap();
    assert_eq!((p.source.rows, p.source.invalid, p.items), (33, 2, 31));
    assert_eq!(p.source.bytes, body.len() as u64);
    let balance = p.balance.unwrap();
    assert_eq!((balance.classes, balance.ratio), (3, 20.0));
    assert_eq!(balance.below_minimum.len(), 1);
    assert_eq!(p.lengths.min, 7);
    assert_eq!(p.lengths.histogram.iter().map(|b| b.items).sum::<u64>(), 31);
}

#[test]
fn a_directory_of_text_files() {
    let dir = Scratch::new("directory");
    dir.write("b.txt", "one two three");
    dir.write("a.txt", "One, two; three.");
    let p = profile(&dir.0, &Fields::default(), &Options::default()).unwrap();
    assert!(p.source.directory);
    assert_eq!((p.items, p.exact.groups), (2, 1));
    assert_eq!(p.exact.examples[0].ids, ["a.txt", "b.txt"]);
}
