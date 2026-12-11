use std::fmt::Debug;
use std::hint::black_box;

use criterion::{criterion_group, criterion_main, Criterion};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct GitHubRepo {
    id: u64,
    name: String,
    repo: String,
    description: Option<String>,
    created_at: String,
    updated_at: String,
    pushed_at: String,
    stars: u64,
    watchers: u64,
    forks: u64,
    default_branch: String,
}

fn compare<T: Debug + PartialEq>(
    c: &mut Criterion,
    dataset: &str,
    implementation: &str,
    expected: &T,
    toon: &str,
    encode: impl Fn(&T) -> String,
    decode: impl Fn(&str) -> T,
) {
    // Every decoder reads the same checked-in bytes, and both directions must
    // preserve the JSON fixture. Never time a rejected or repaired input.
    assert_eq!(&decode(toon), expected, "{implementation}: {dataset}");
    assert_eq!(
        &decode(&encode(expected)),
        expected,
        "{implementation}: round trip"
    );

    let mut group = c.benchmark_group(dataset);
    group.bench_function(format!("encode/{implementation}"), |b| {
        b.iter(|| encode(black_box(expected)))
    });
    group.bench_function(format!("decode/{implementation}"), |b| {
        b.iter(|| decode(black_box(toon)))
    });
    group.finish();
}

fn comparison(c: &mut Criterion) {
    let repos: Vec<GitHubRepo> =
        serde_json::from_str(include_str!("../../data/github-repos.json")).unwrap();
    let table = include_str!("../../data/github-repos.toon");
    let universe: Value =
        serde_json::from_str(include_str!("../../data/peanuts_universe.json")).unwrap();
    let nested = include_str!("../../data/peanuts_universe.toon");

    compare(
        c,
        "github-typed",
        "previous",
        &repos,
        table,
        |v| previous::to_string(v).unwrap(),
        |s| previous::from_str(s).unwrap(),
    );
    compare(
        c,
        "github-typed",
        "current",
        &repos,
        table,
        |v| current::to_string(v).unwrap(),
        |s| current::from_str(s).unwrap(),
    );
    compare(
        c,
        "github-typed",
        "official",
        &repos,
        table,
        |v| toon_format::encode_default(v).unwrap(),
        |s| toon_format::decode_default(s).unwrap(),
    );
    compare(
        c,
        "universe-value",
        "previous",
        &universe,
        nested,
        |v| previous::to_string(v).unwrap(),
        |s| previous::decode_to_value(s).unwrap(),
    );
    compare(
        c,
        "universe-value",
        "current",
        &universe,
        nested,
        |v| current::to_string(v).unwrap(),
        |s| current::decode_to_value(s).unwrap(),
    );
    compare(
        c,
        "universe-value",
        "official",
        &universe,
        nested,
        |v| toon_format::encode_default(v).unwrap(),
        |s| toon_format::decode_default(s).unwrap(),
    );
}

criterion_group!(benches, comparison);
criterion_main!(benches);
