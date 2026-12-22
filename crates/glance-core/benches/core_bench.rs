use compact_str::CompactString;
use criterion::{Criterion, criterion_group, criterion_main};
use glance_core::{
    ControlRole, FindOptions, FormatOptions, FuzzyFinder, PatternFlags, PruneOptions, RawNode,
    Rect, StableIdRegistry, TreeArena, compute_diff, format_diff, format_snapshot,
};
use std::hint::black_box;

fn synthetic_tree(count: usize) -> Vec<RawNode> {
    let win = Rect::new(0, 0, 1920, 1080);
    let mut raw = Vec::with_capacity(count);
    raw.push(RawNode::uia(None, ControlRole::Window, "VS Code - Workspace", win));
    for i in 1..count {
        let parent = if i < 20 { 0 } else { (i % 19) + 1 };
        let role = match i % 5 {
            0 => ControlRole::Pane,
            1 => ControlRole::Button,
            2 => ControlRole::MenuItem,
            3 => ControlRole::Text,
            _ => ControlRole::Edit,
        };
        let mut node = RawNode::uia(
            Some(parent),
            role,
            if role == ControlRole::Pane {
                CompactString::default()
            } else {
                CompactString::from(format!("Elemento {i} Configurações"))
            },
            Rect::new(((i * 37) % 1800) as i32, ((i * 23) % 1000) as i32, 100, 28),
        );
        node.runtime_id = vec![42, i as i32];
        if role != ControlRole::Pane && role != ControlRole::Text {
            node.patterns = PatternFlags::INVOKE;
        }
        raw.push(node);
    }
    raw
}

fn bench_core(c: &mut Criterion) {
    let raw = synthetic_tree(5_000);
    let win = Rect::new(0, 0, 1920, 1080);
    let opts = PruneOptions::default();

    c.bench_function("prune_5000_nodes", |b| {
        let mut reg = StableIdRegistry::new();
        b.iter(|| {
            black_box(TreeArena::build_pruned(
                black_box(&raw),
                win,
                1,
                opts,
                &mut reg,
            ))
        })
    });

    let mut reg = StableIdRegistry::new();
    let a1 = TreeArena::build_pruned(&raw, win, 1, opts, &mut reg);
    let mut raw2 = raw.clone();
    raw2[10].name = CompactString::const_new("Salvar arquivo");
    let a2 = TreeArena::build_pruned(&raw2, win, 2, opts, &mut reg);

    c.bench_function("diff_unchanged_merkle", |b| {
        b.iter(|| black_box(compute_diff(black_box(&a1), black_box(&a1))))
    });

    c.bench_function("diff_5000_nodes_1_change", |b| {
        b.iter(|| black_box(compute_diff(black_box(&a1), black_box(&a2))))
    });

    let mut out = String::with_capacity(64 * 1024);
    let diff = compute_diff(&a1, &a2);
    c.bench_function("format_snapshot", |b| {
        b.iter(|| {
            format_snapshot(&a1, "w1", "VS Code", FormatOptions::default(), &mut out);
            black_box(out.len())
        })
    });

    c.bench_function("format_diff", |b| {
        b.iter(|| {
            format_diff(&diff, &a2, 1, "w1", FormatOptions::default(), &mut out);
            black_box(out.len())
        })
    });

    let mut finder = FuzzyFinder::new();
    let fopts = FindOptions {
        query: "salvar arquivo".into(),
        limit: 10,
        ..Default::default()
    };
    c.bench_function("fuzzy_find_5000", |b| {
        b.iter(|| black_box(finder.find(black_box(&a2), black_box(&fopts))))
    });
}

criterion_group!(benches, bench_core);
criterion_main!(benches);
