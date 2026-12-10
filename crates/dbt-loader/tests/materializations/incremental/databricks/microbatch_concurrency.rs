use super::append::{mock_existing_table, mock_incremental_strategy};
use super::*;
use crate::macro_test_harness::assert_not_executed_contains;

/// Where a batch sits in a microbatch run.
#[derive(Clone, Copy, Debug)]
enum Position {
    First,
    Middle,
    Last,
}

/// How the run is configured for concurrency.
#[derive(Clone, Copy, Debug)]
enum Mode {
    /// `concurrent_batches: true` and `use_concurrent_microbatch` is on.
    Concurrent,
    /// `concurrent_batches: true` but `use_concurrent_microbatch` is off.
    FlagOff,
    /// `use_concurrent_microbatch` is on but `concurrent_batches` is not set.
    ConfigUnset,
}

/// Renders the incremental materialization for one batch of a model whose table exists.
/// `position` is `None` for a model that is not running as microbatch.
fn render_batch(
    materialization_v2: bool,
    position: Option<Position>,
    mode: Mode,
) -> MacroTestHarness {
    let harness = mock_existing_table(build_harness_with_behavior_flags([
        ("use_materialization_v2", materialization_v2),
        ("use_concurrent_microbatch", !matches!(mode, Mode::FlagOff)),
    ]));
    mock_incremental_strategy(&harness);

    let concurrent_batches = match mode {
        Mode::ConfigUnset => Value::from(()),
        Mode::Concurrent | Mode::FlagOff => Value::from(true),
    };
    // `zorder` makes the materialization run OPTIMIZE after the write.
    let config = incremental_config_with_options(
        Some("append"),
        false,
        false,
        true,
        None,
        BTreeMap::from([
            ("concurrent_batches", concurrent_batches),
            ("zorder", Value::from(vec![Value::from("id")])),
        ]),
    );
    config.on("persist_relation_docs", |_args| Ok(Value::from(true)));
    let mut ctx = incremental_ctx_with_config(&harness, config);
    ctx.insert(
        "model".to_string(),
        Value::from_serialize(BTreeMap::from([
            ("name", Value::from("my_incr")),
            ("description", Value::from("a model")),
            ("columns", Value::from(BTreeMap::<String, Value>::new())),
            ("language", Value::from("sql")),
            ("compiled_code", Value::from("SELECT id, name FROM source")),
        ])),
    );
    if let Some(position) = position {
        ctx.insert(
            "__dbt_microbatch_is_first_batch__".to_string(),
            Value::from(matches!(position, Position::First)),
        );
        ctx.insert(
            "__dbt_microbatch_is_last_batch__".to_string(),
            Value::from(matches!(position, Position::Last)),
        );
    }
    render_incremental(&harness, ADAPTER, ctx)
        .unwrap_or_else(|e| panic!("incremental materialization failed: {e:?}"));
    harness
}

fn assert_runs_table_maintenance(harness: &MacroTestHarness, case: &str) {
    println!("case: {case}");
    harness
        .mock()
        .observed_calls()
        .assert_called("get_relation_config");
    assert_executed_contains(harness.mock(), "optimize");
}

fn assert_skips_table_maintenance(harness: &MacroTestHarness, case: &str) {
    println!("case: {case}");
    harness
        .mock()
        .observed_calls()
        .assert_not_called("get_relation_config");
    assert_not_executed_contains(harness.mock(), "optimize");
}

#[test]
fn middle_batches_of_a_concurrent_run_skip_table_maintenance() {
    for materialization_v2 in [false, true] {
        let harness = render_batch(materialization_v2, Some(Position::Middle), Mode::Concurrent);
        assert_skips_table_maintenance(&harness, &format!("v2={materialization_v2}"));
    }
}

#[test]
fn first_and_last_batches_keep_table_maintenance() {
    for materialization_v2 in [false, true] {
        for position in [Position::First, Position::Last] {
            let harness = render_batch(materialization_v2, Some(position), Mode::Concurrent);
            assert_runs_table_maintenance(
                &harness,
                &format!("v2={materialization_v2} {position:?}"),
            );
        }
    }
}

#[test]
fn runs_that_are_not_concurrent_keep_table_maintenance_in_every_batch() {
    for materialization_v2 in [false, true] {
        for mode in [Mode::FlagOff, Mode::ConfigUnset] {
            let harness = render_batch(materialization_v2, Some(Position::Middle), mode);
            assert_runs_table_maintenance(&harness, &format!("v2={materialization_v2} {mode:?}"));
        }
        // A model that is not microbatch keeps its maintenance even when the project sets
        // `concurrent_batches: true` for every model.
        let harness = render_batch(materialization_v2, None, Mode::Concurrent);
        assert_runs_table_maintenance(&harness, &format!("v2={materialization_v2} not microbatch"));
    }
}

/// The v1 materialization comments on the table after every batch. The v2 one does not.
/// A concurrent run comments once, in the first batch, which runs alone.
#[test]
fn a_concurrent_run_comments_on_the_table_only_in_the_first_batch() {
    let first = render_batch(false, Some(Position::First), Mode::Concurrent);
    assert_executed_contains(first.mock(), "comment on");
    for position in [Position::Middle, Position::Last] {
        let harness = render_batch(false, Some(position), Mode::Concurrent);
        assert_not_executed_contains(harness.mock(), "comment on");
    }
    for mode in [Mode::FlagOff, Mode::ConfigUnset] {
        let harness = render_batch(false, Some(Position::Last), mode);
        assert_executed_contains(harness.mock(), "comment on");
    }
}
