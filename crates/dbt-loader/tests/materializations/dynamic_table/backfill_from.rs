//! `backfill_from` and `frozen_where` on regular dynamic tables.
//!
//! A backfill only happens when the dynamic table is created, and Snowflake cannot change the
//! source of an existing one, not even with CREATE OR ALTER: an added or changed source rebuilds
//! the table with CREATE OR REPLACE. `frozen_where` is Snowflake's newer name for
//! `immutable_where`; either config sets the frozen region a regular dynamic table needs to be
//! backfilled.

use super::*;

/// A dynamic table with the frozen region `backfill_from` requires.
fn backfill_local_config(backfill_from: &str) -> LocalConfig {
    LocalConfig {
        immutable_where: Some("id < 0".to_string()),
        backfill_from: Some(backfill_from.to_string()),
        ..base_local_config()
    }
}

/// [`matching_remote_state`] for a table created from [`backfill_local_config`].
fn backfill_remote_state(backfill_from: Option<&str>) -> RemoteState {
    RemoteState {
        immutable_where: Some("IMMUTABLE WHERE (id < 0)".to_string()),
        backfill_from: backfill_from.map(str::to_string),
        ..matching_remote_state()
    }
}

fn create_or_alter() -> FixtureOptions {
    FixtureOptions {
        create_or_alter: true,
        ..Default::default()
    }
}

#[test]
fn create_emits_backfill_from_before_execute_as_user_and_row_timestamp() {
    let fixture = fixture(None, RemoteState::default());
    let local = LocalConfig {
        execute_as_user: Some("SVC".to_string()),
        row_timestamp: Some(true),
        ..backfill_local_config("src_hist")
    };
    render_ok(&fixture, &local, false, "apply");

    assert_eq!(
        fixture.executed(),
        vec![format!(
            "create dynamic table {RENDERED_RELATION} target_lag = '1 minute' warehouse = WH refresh_mode = AUTO initialize = ON_CREATE scheduler = 'ENABLE' immutable where (id < 0) backfill from TEST_DB.TEST_SCHEMA.src_hist execute as user SVC row_timestamp = true as ( {MODEL_SQL} )"
        )]
    );
}

#[test]
fn replace_re_declares_the_backfill() {
    let fixture = fixture(
        Some(RelationType::DynamicTable),
        backfill_remote_state(Some("TEST_DB.OTHER_SCHEMA.SRC_HIST")),
    );
    render_ok(
        &fixture,
        &backfill_local_config("other_schema.src_hist"),
        true,
        "apply",
    );

    assert_eq!(
        fixture.executed(),
        vec![format!(
            "create or replace dynamic table {RENDERED_RELATION} target_lag = '1 minute' warehouse = WH refresh_mode = AUTO initialize = ON_CREATE scheduler = 'ENABLE' immutable where (id < 0) backfill from TEST_DB.other_schema.src_hist as ( {MODEL_SQL} )"
        )],
        "a replace must re-declare the backfill, or the new table is built without it"
    );
}

#[test]
fn backfill_from_added_to_an_existing_dynamic_table_replaces_it() {
    for options in [FixtureOptions::default(), create_or_alter()] {
        let fixture = fixture_with(
            Some(RelationType::DynamicTable),
            backfill_remote_state(None),
            options,
        );
        render_ok(&fixture, &backfill_local_config("src_hist"), false, "apply");

        assert_eq!(
            fixture.executed(),
            vec![format!(
                "create or replace dynamic table {RENDERED_RELATION} target_lag = '1 minute' warehouse = WH refresh_mode = AUTO initialize = ON_CREATE scheduler = 'ENABLE' immutable where (id < 0) backfill from TEST_DB.TEST_SCHEMA.src_hist as ( {MODEL_SQL} )"
            )],
            "a backfill only happens at creation, so adding one is a rebuild"
        );
    }
}

#[test]
fn a_changed_backfill_source_replaces_even_under_create_or_alter() {
    let fixture = fixture_with(
        Some(RelationType::DynamicTable),
        backfill_remote_state(Some("TEST_DB.TEST_SCHEMA.OTHER")),
        create_or_alter(),
    );
    render_ok(&fixture, &backfill_local_config("src_hist"), false, "apply");

    let executed = fixture.executed();
    assert_eq!(executed.len(), 1, "got: {executed:?}");
    assert!(
        executed[0].starts_with("create or replace dynamic table"),
        "CREATE OR ALTER cannot change the backfill source, got: {executed:?}"
    );
}

#[test]
fn create_or_alter_restates_an_unchanged_backfill() {
    let fixture = fixture_with(
        Some(RelationType::DynamicTable),
        backfill_remote_state(Some("SRC_HIST")),
        create_or_alter(),
    );
    render_ok(&fixture, &backfill_local_config("src_hist"), false, "apply");

    assert_eq!(
        fixture.executed(),
        vec![format!(
            "create or alter dynamic table {RENDERED_RELATION} target_lag = '1 minute' warehouse = WH refresh_mode = AUTO scheduler = 'ENABLE' immutable where (id < 0) backfill from TEST_DB.TEST_SCHEMA.src_hist as ( {MODEL_SQL} )"
        )],
        "CREATE OR ALTER rejects a statement that drops the backfill, so it is restated"
    );
}

#[test]
fn backfill_from_change_respects_on_configuration_change_continue() {
    let fixture = fixture(
        Some(RelationType::DynamicTable),
        backfill_remote_state(Some("TEST_DB.TEST_SCHEMA.OTHER")),
    );
    render_ok(
        &fixture,
        &backfill_local_config("src_hist"),
        false,
        "continue",
    );

    assert!(
        fixture.executed().is_empty(),
        "got: {:?}",
        fixture.executed()
    );
    assert_eq!(fixture.raw_results(), vec!["main=skip".to_string()]);
}

#[test]
fn backfill_from_naming_the_same_table_differently_is_not_a_change() {
    // SHOW reports the name as written in the DDL, case-folded but not qualified.
    for (config, readback) in [
        ("src_hist", "SRC_HIST"),
        ("src_hist", "TEST_SCHEMA.SRC_HIST"),
        ("TEST_SCHEMA.src_hist", "TEST_DB.TEST_SCHEMA.SRC_HIST"),
        ("test_db.test_schema.src_hist", "SRC_HIST"),
    ] {
        let fixture = fixture(
            Some(RelationType::DynamicTable),
            backfill_remote_state(Some(readback)),
        );
        render_ok(&fixture, &backfill_local_config(config), false, "apply");

        assert!(
            fixture.executed().is_empty(),
            "config {config:?} and readback {readback:?} name the same table, got: {:?}",
            fixture.executed()
        );
    }
}

#[test]
fn removing_backfill_from_is_not_a_change() {
    let fixture = fixture(
        Some(RelationType::DynamicTable),
        backfill_remote_state(Some("TEST_DB.TEST_SCHEMA.SRC_HIST")),
    );
    let local = LocalConfig {
        immutable_where: Some("id < 0".to_string()),
        ..base_local_config()
    };
    render_ok(&fixture, &local, false, "apply");

    assert!(
        fixture.executed().is_empty(),
        "got: {:?}",
        fixture.executed()
    );
}

#[test]
fn backfill_from_without_a_frozen_region_fails() {
    let fixture = fixture(None, RemoteState::default());
    let local = LocalConfig {
        backfill_from: Some("src_hist".to_string()),
        ..base_local_config()
    };
    let err = render(&fixture, &local, false, "apply").expect_err("should be rejected");
    assert!(
        format!("{err:?}").contains("`backfill_from` requires `frozen_where`"),
        "got: {err:?}"
    );
}

#[test]
fn frozen_where_is_emitted_with_its_own_keyword() {
    let fixture = fixture(None, RemoteState::default());
    let local = LocalConfig {
        immutable_where: None,
        frozen_where: Some("id < 0".to_string()),
        ..backfill_local_config("src_hist")
    };
    render_ok(&fixture, &local, false, "apply");

    assert_eq!(
        fixture.executed(),
        vec![format!(
            "create dynamic table {RENDERED_RELATION} target_lag = '1 minute' warehouse = WH refresh_mode = AUTO initialize = ON_CREATE scheduler = 'ENABLE' frozen where (id < 0) backfill from TEST_DB.TEST_SCHEMA.src_hist as ( {MODEL_SQL} )"
        )]
    );
}

#[test]
fn frozen_where_reads_back_from_the_immutable_where_column() {
    // SHOW fills `immutable_where` whichever keyword created the table.
    let fixture = fixture(
        Some(RelationType::DynamicTable),
        RemoteState {
            immutable_where: Some("IMMUTABLE WHERE (id < 0)".to_string()),
            ..matching_remote_state()
        },
    );
    let local = LocalConfig {
        frozen_where: Some("id < 0".to_string()),
        ..base_local_config()
    };
    render_ok(&fixture, &local, false, "apply");

    assert!(
        fixture.executed().is_empty(),
        "got: {:?}",
        fixture.executed()
    );
}

#[test]
fn a_changed_frozen_where_is_altered_in_place() {
    let fixture = fixture(
        Some(RelationType::DynamicTable),
        RemoteState {
            immutable_where: Some("IMMUTABLE WHERE (id < 0)".to_string()),
            ..matching_remote_state()
        },
    );
    let local = LocalConfig {
        frozen_where: Some("id < 1".to_string()),
        ..base_local_config()
    };
    render_ok(&fixture, &local, false, "apply");

    assert_eq!(
        fixture.executed(),
        vec![format!(
            "alter dynamic table {RENDERED_RELATION} set frozen where (id < 1)"
        )]
    );
}

#[test]
fn frozen_where_and_immutable_where_together_fail() {
    let fixture = fixture(None, RemoteState::default());
    let local = LocalConfig {
        immutable_where: Some("id < 0".to_string()),
        frozen_where: Some("id < 0".to_string()),
        ..base_local_config()
    };
    let err = render(&fixture, &local, false, "apply").expect_err("should be rejected");
    assert!(
        format!("{err:?}").contains("set either `frozen_where` or `immutable_where`"),
        "got: {err:?}"
    );
}
