//! Custom incremental dynamic tables (`refresh_mode='CUSTOM_INCREMENTAL'`): a dynamic table whose
//! refresh is one DML statement, `create dynamic table X (<cols>) ... refresh using (<dml>)`.

use super::*;

const CI_TEMP_RELATION: &str = "TEST_DB.TEST_SCHEMA.MY_DT__dbt_tmp";
const CI_COLUMNS_DDL: &str = r#"("ID" NUMBER(38,0), "AMOUNT" NUMBER(38,2), "IS_DELETED" BOOLEAN)"#;
const CI_UPDATE_SET: &str = r#"update set "ID" = DBT_INTERNAL_SOURCE."ID", "AMOUNT" = DBT_INTERNAL_SOURCE."AMOUNT", "IS_DELETED" = DBT_INTERNAL_SOURCE."IS_DELETED""#;
const CI_INSERT: &str = r#"insert ("ID", "AMOUNT", "IS_DELETED") values (DBT_INTERNAL_SOURCE."ID", DBT_INTERNAL_SOURCE."AMOUNT", DBT_INTERNAL_SOURCE."IS_DELETED")"#;

/// A `snowflake.refresh_using` block: `strategy='merge'` and `unique_key='id'`, with `entries`
/// added or replaced. An undefined value drops the key.
fn refresh_using(entries: &[(&str, Value)]) -> Option<Value> {
    let mut block = BTreeMap::from([
        ("strategy".to_string(), Value::from("merge")),
        ("unique_key".to_string(), Value::from("id")),
    ]);
    for (key, value) in entries {
        if value.is_undefined() {
            block.remove(*key);
        } else {
            block.insert(key.to_string(), value.clone());
        }
    }
    Some(Value::from_serialize(block))
}

/// A merge CI DT with a refreshing schedule.
fn ci_local_config() -> LocalConfig {
    LocalConfig {
        refresh_mode: Some("CUSTOM_INCREMENTAL".to_string()),
        refresh_using: refresh_using(&[]),
        ..base_local_config()
    }
}

/// The readback of a CI DT already matching [`ci_local_config`].
fn ci_matching_remote_state() -> RemoteState {
    RemoteState {
        refresh_mode: Some("CUSTOM_INCREMENTAL".to_string()),
        ..matching_remote_state()
    }
}

fn render_ci(
    fixture: &Fixture,
    local: &LocalConfig,
    full_refresh: bool,
) -> dbt_common::FsResult<String> {
    render_sql(fixture, local, CI_SQL, full_refresh, "apply")
}

/// The discovery statement: the model rendered with `changes()` starting now, run zero-row into
/// a temporary table.
fn ci_discovery_sql() -> String {
    format!(
        "create or replace temporary table {CI_TEMP_RELATION} as ( select * from ( select o.id, o.amount, o.METADATA$ACTION = 'DELETE' as is_deleted from RAW.PUBLIC.ORDERS changes(information => DEFAULT) at(offset => 0) as o ) limit 0 ) ;"
    )
}

/// The stored merge body for [`ci_local_config`].
fn ci_merge_body(sql: &str) -> String {
    format!(
        "merge into SELF as DBT_INTERNAL_DEST using ( {sql} ) as DBT_INTERNAL_SOURCE on DBT_INTERNAL_DEST.id = DBT_INTERNAL_SOURCE.id when matched then {CI_UPDATE_SET} when not matched then {CI_INSERT}"
    )
}

/// [`CI_UPDATE_SET`] with `is_deleted` excluded.
const CI_UPDATE_SET_WITHOUT_IS_DELETED: &str =
    r#"update set "ID" = DBT_INTERNAL_SOURCE."ID", "AMOUNT" = DBT_INTERNAL_SOURCE."AMOUNT""#;

/// The `on` clause of [`ci_local_config`]'s merge.
const CI_ON_ID: &str = "DBT_INTERNAL_DEST.id = DBT_INTERNAL_SOURCE.id";

/// A merge body over [`CI_SQL`] matching on `on`, with `update` as the matched-row action (none
/// leaves matched rows alone).
fn ci_merge_body_with(on: &str, update: Option<&str>) -> String {
    let when_matched = update.map_or(String::new(), |u| format!(" when matched then {u}"));
    format!(
        "merge into SELF as DBT_INTERNAL_DEST using ( {CI_SQL} ) as DBT_INTERNAL_SOURCE on {on}{when_matched} when not matched then {CI_INSERT}"
    )
}

/// Creates a CI DT from `local` with no existing relation, and returns its DDL (the statement
/// after discovery).
fn ci_create_ddl_for(local: &LocalConfig) -> String {
    let fixture = fixture(None, RemoteState::default());
    render_ci(&fixture, local, false).expect("CI DT should render");
    let executed = fixture.executed();
    assert_eq!(executed[0], ci_discovery_sql());
    executed[1].clone()
}

/// The discovered columns, as the insert names and selects them.
const CI_COLUMN_LIST: &str = r#""ID", "AMOUNT", "IS_DELETED""#;

/// A `snowflake.refresh_using` block with `strategy='append'` and no `unique_key`, with `entries`
/// added or replaced.
fn append_refresh_using(entries: &[(&str, Value)]) -> Option<Value> {
    let mut entries = entries.to_vec();
    entries.insert(0, ("strategy", Value::from("append")));
    entries.insert(1, ("unique_key", Value::UNDEFINED));
    refresh_using(&entries)
}

/// An append CI DT with a refreshing schedule.
fn ci_append_local_config() -> LocalConfig {
    LocalConfig {
        refresh_using: append_refresh_using(&[]),
        ..ci_local_config()
    }
}

/// The stored append body for [`ci_append_local_config`].
fn ci_append_body(sql: &str) -> String {
    format!("insert into SELF ({CI_COLUMN_LIST}) {sql}")
}

fn ci_ddl(verb: &str, body: &str) -> String {
    format!(
        "{verb} dynamic table {RENDERED_RELATION} {CI_COLUMNS_DDL} target_lag = '1 minute' warehouse = WH refresh_mode = CUSTOM_INCREMENTAL initialize = ON_CREATE scheduler = 'ENABLE' refresh using ( {body} )"
    )
}

/// `refresh using (...)`, through its closing paren, as rendered: no whitespace normalization.
fn raw_refresh_using_body(ddl: &str) -> String {
    let start = ddl
        .find("refresh using (")
        .expect("a CI DT DDL has a refresh using body");
    let end = ddl.rfind(')').expect("the refresh using body is closed");
    ddl[start..=end].to_string()
}

fn assert_render_error(result: dbt_common::FsResult<String>, fixture: &Fixture, needle: &str) {
    let err = result.expect_err("the materialization must raise");
    assert!(
        format!("{err:?}").contains(needle),
        "error should mention `{needle}`, got: {err:?}"
    );
    assert!(
        fixture.executed().is_empty(),
        "nothing must run when validation fails, got: {:?}",
        fixture.executed()
    );
}

#[test]
fn ci_create_discovers_columns_and_stores_a_merge_body() {
    let fixture = fixture(None, RemoteState::default());
    render_ci(&fixture, &ci_local_config(), false).expect("CI DT should render");

    assert_eq!(
        fixture.executed(),
        vec![ci_discovery_sql(), ci_ddl("create", &ci_merge_body(CI_SQL))],
        "a first build discovers the columns, then creates the CI DT with them"
    );
    fixture
        .harness
        .mock()
        .observed_calls()
        .assert_called("drop_relation");
}

#[test]
fn ci_full_refresh_replaces_with_the_same_body_as_create() {
    let created = fixture(None, RemoteState::default());
    render_ci(&created, &ci_local_config(), false).expect("create should render");
    let replaced = fixture(Some(RelationType::DynamicTable), ci_matching_remote_state());
    render_ci(&replaced, &ci_local_config(), true).expect("full refresh should render");

    assert_eq!(
        replaced.executed(),
        vec![
            ci_discovery_sql(),
            ci_ddl("create or replace", &ci_merge_body(CI_SQL))
        ],
        "--full-refresh rediscovers the columns and replaces the CI DT"
    );
    assert_eq!(
        raw_refresh_using_body(&created.executed_raw()[1]),
        raw_refresh_using_body(&replaced.executed_raw()[1]),
        "create and replace must store a byte-identical refresh body"
    );
}

#[test]
fn ci_composite_key_and_delete_condition() {
    let local = LocalConfig {
        refresh_using: refresh_using(&[
            ("unique_key", Value::from(vec!["id", "amount"])),
            (
                "delete_condition",
                Value::from("DBT_INTERNAL_SOURCE.is_deleted"),
            ),
        ]),
        ..ci_local_config()
    };

    let body = format!(
        "merge into SELF as DBT_INTERNAL_DEST using ( {CI_SQL} ) as DBT_INTERNAL_SOURCE on DBT_INTERNAL_DEST.id = DBT_INTERNAL_SOURCE.id and DBT_INTERNAL_DEST.amount = DBT_INTERNAL_SOURCE.amount when matched and coalesce(DBT_INTERNAL_SOURCE.is_deleted, false) then delete when matched then {CI_UPDATE_SET} when not matched and not coalesce(DBT_INTERNAL_SOURCE.is_deleted, false) then {CI_INSERT}"
    );
    assert_eq!(ci_create_ddl_for(&local), ci_ddl("create", &body));
}

#[test]
fn ci_model_starting_with_a_cte_is_wrapped_in_a_subquery() {
    let fixture = fixture(None, RemoteState::default());
    let sql = "with latest as (select * from RAW.PUBLIC.STOCK changes(information => DEFAULT)) select * from latest";
    render_sql(&fixture, &ci_local_config(), sql, false, "apply").expect("CI DT should render");

    assert_eq!(fixture.executed()[1], ci_ddl("create", &ci_merge_body(sql)));
}

#[test]
fn ci_regular_to_custom_incremental_switch_replaces() {
    let fixture = fixture(
        Some(RelationType::DynamicTable),
        RemoteState {
            refresh_mode: Some("INCREMENTAL".to_string()),
            ..matching_remote_state()
        },
    );
    render_ci(&fixture, &ci_local_config(), false).expect("switch should render");

    assert_eq!(
        fixture.executed(),
        vec![
            ci_discovery_sql(),
            ci_ddl("create or replace", &ci_merge_body(CI_SQL))
        ]
    );
    assert_eq!(
        fixture.describe_calls(),
        1,
        "the switch reuses the changeset's describe"
    );
}

#[test]
fn ci_switch_respects_on_configuration_change() {
    let regular = || RemoteState {
        refresh_mode: Some("INCREMENTAL".to_string()),
        ..matching_remote_state()
    };

    let fixture_continue = fixture(Some(RelationType::DynamicTable), regular());
    render_sql(
        &fixture_continue,
        &ci_local_config(),
        CI_SQL,
        false,
        "continue",
    )
    .expect("`continue` should render");
    assert!(
        fixture_continue.executed().is_empty(),
        "got: {:?}",
        fixture_continue.executed()
    );
    assert_eq!(
        fixture_continue.raw_results(),
        vec!["main=skip".to_string()]
    );

    let fixture_fail = fixture(Some(RelationType::DynamicTable), regular());
    let result = render_sql(&fixture_fail, &ci_local_config(), CI_SQL, false, "fail");
    assert_render_error(
        result,
        &fixture_fail,
        "`on_configuration_change` was set to `fail`",
    );

    // CI DT -> regular: the refresh_mode diff flags AUTO vs. CUSTOM_INCREMENTAL.
    let fixture_back = fixture(Some(RelationType::DynamicTable), ci_matching_remote_state());
    let result = render(&fixture_back, &base_local_config(), false, "fail");
    assert_render_error(
        result,
        &fixture_back,
        "`on_configuration_change` was set to `fail`",
    );

    let fixture_back = fixture(Some(RelationType::DynamicTable), ci_matching_remote_state());
    render(&fixture_back, &base_local_config(), false, "continue")
        .expect("`continue` must not raise");
    assert!(
        fixture_back.executed().is_empty(),
        "`continue` must skip CI DT -> regular, got: {:?}",
        fixture_back.executed()
    );
}

#[test]
fn ci_custom_incremental_to_regular_switch_replaces() {
    // The local side leaves refresh_mode unset (AUTO). The refresh_mode diff treats AUTO as
    // matching any live mode except CUSTOM_INCREMENTAL, so this is a change that needs a rebuild.
    let fixture = fixture(Some(RelationType::DynamicTable), ci_matching_remote_state());
    render_ok(&fixture, &base_local_config(), false, "apply");

    assert_eq!(
        fixture.executed(),
        vec![format!(
            "create or replace dynamic table {RENDERED_RELATION} target_lag = '1 minute' warehouse = WH refresh_mode = AUTO initialize = ON_CREATE scheduler = 'ENABLE' as ( {MODEL_SQL} )"
        )]
    );
    assert_eq!(fixture.describe_calls(), 1);
}

#[test]
fn ci_unchanged_is_a_no_op_without_discovery() {
    let fixture = fixture(Some(RelationType::DynamicTable), ci_matching_remote_state());
    render_ci(&fixture, &ci_local_config(), false).expect("CI DT should render");

    assert!(
        fixture.executed().is_empty(),
        "got: {:?}",
        fixture.executed()
    );
    assert_eq!(fixture.raw_results(), vec!["main=skip".to_string()]);
    fixture
        .harness
        .mock()
        .observed_calls()
        .assert_not_called("get_columns_in_relation");
}

#[test]
fn ci_target_lag_change_is_altered_in_place() {
    // Same as a regular dynamic table: properties ALTER can change are altered, not replaced.
    let fixture = fixture(Some(RelationType::DynamicTable), ci_matching_remote_state());
    let local = LocalConfig {
        target_lag: Some("5 minutes".to_string()),
        ..ci_local_config()
    };
    render_ci(&fixture, &local, false).expect("CI DT should render");

    assert_eq!(
        fixture.executed(),
        vec![format!(
            "alter dynamic table {RENDERED_RELATION} set target_lag = '5 minutes'"
        )]
    );
    fixture
        .harness
        .mock()
        .observed_calls()
        .assert_not_called("get_columns_in_relation");
}

#[test]
fn ci_without_target_lag_is_refreshed_after_the_build() {
    let fixture = fixture(None, RemoteState::default());
    let local = LocalConfig {
        target_lag: None,
        ..ci_local_config()
    };
    render_ci(&fixture, &local, false).expect("CI DT should render");

    assert_eq!(
        fixture.executed(),
        vec![
            ci_discovery_sql(),
            format!(
                "create dynamic table {RENDERED_RELATION} {CI_COLUMNS_DDL} warehouse = WH refresh_mode = CUSTOM_INCREMENTAL initialize = ON_CREATE scheduler = 'DISABLE' refresh using ( {} )",
                ci_merge_body(CI_SQL)
            ),
            format!("alter dynamic table {RENDERED_RELATION} refresh"),
        ]
    );
}

#[test]
fn ci_merge_column_lists_accept_a_single_column_name() {
    let local = LocalConfig {
        refresh_using: refresh_using(&[("merge_exclude_columns", Value::from("is_deleted"))]),
        ..ci_local_config()
    };
    let body = ci_merge_body_with(CI_ON_ID, Some(CI_UPDATE_SET_WITHOUT_IS_DELETED));
    assert_eq!(ci_create_ddl_for(&local), ci_ddl("create", &body));

    let local = LocalConfig {
        merge_update_columns: Some(Value::from("amount")),
        refresh_using: refresh_using(&[]),
        ..ci_local_config()
    };
    let body = ci_merge_body_with(
        CI_ON_ID,
        Some("update set amount = DBT_INTERNAL_SOURCE.amount"),
    );
    assert_eq!(ci_create_ddl_for(&local), ci_ddl("create", &body));
}
#[test]
fn ci_merge_column_lists_fall_back_as_a_pair() {
    // A block setting only `merge_exclude_columns` doesn't meet a top-level
    // `merge_update_columns` (from a folder, say): the block's pair is used.
    let local = LocalConfig {
        merge_update_columns: Some(Value::from(vec!["amount"])),
        refresh_using: refresh_using(&[("merge_exclude_columns", Value::from(vec!["is_deleted"]))]),
        ..ci_local_config()
    };
    let body = ci_merge_body_with(CI_ON_ID, Some(CI_UPDATE_SET_WITHOUT_IS_DELETED));
    assert_eq!(ci_create_ddl_for(&local), ci_ddl("create", &body));
}

#[test]
fn ci_every_column_excluded_leaves_matched_rows_alone() {
    let local = LocalConfig {
        refresh_using: refresh_using(&[(
            "merge_exclude_columns",
            Value::from(vec!["id", "amount", "is_deleted"]),
        )]),
        ..ci_local_config()
    };
    let body = ci_merge_body_with(CI_ON_ID, None);
    assert_eq!(ci_create_ddl_for(&local), ci_ddl("create", &body));
}

#[test]
fn ci_refresh_using_change_without_create_or_alter_is_a_no_op() {
    // With the flag off, `snowflake.refresh_using` isn't a configuration change Snowflake can
    // read back, so editing it, like editing the model SQL, needs --full-refresh.
    let fixture = fixture(Some(RelationType::DynamicTable), ci_matching_remote_state());
    let local = LocalConfig {
        refresh_using: refresh_using(&[("unique_key", Value::from("amount"))]),
        ..ci_local_config()
    };
    render_ci(&fixture, &local, false).expect("CI DT should render");
    assert!(
        fixture.executed().is_empty(),
        "got: {:?}",
        fixture.executed()
    );
    assert_eq!(fixture.raw_results(), vec!["main=skip".to_string()]);
}

#[test]
fn ci_transient_change_replaces() {
    for create_or_alter in [false, true] {
        let fixture = fixture_with(
            Some(RelationType::DynamicTable),
            RemoteState {
                transient: Some(false),
                ..ci_matching_remote_state()
            },
            FixtureOptions {
                create_or_alter,
                ..Default::default()
            },
        );
        let local = LocalConfig {
            transient: Some(true),
            ..ci_local_config()
        };
        render_ci(&fixture, &local, false).expect("CI DT should render");
        assert_eq!(
            fixture.executed(),
            vec![
                ci_discovery_sql(),
                ci_ddl("create or replace transient", &ci_merge_body(CI_SQL)),
            ],
            "create_or_alter={create_or_alter}"
        );
    }
}

#[test]
fn ci_over_an_existing_table_replaces_it() {
    for create_or_alter in [false, true] {
        let fixture = fixture_with(
            Some(RelationType::Table),
            RemoteState::default(),
            FixtureOptions {
                create_or_alter,
                ..Default::default()
            },
        );
        render_ci(&fixture, &ci_local_config(), false).expect("CI DT should render");
        // The table is moved aside, the CI DT created, then the backup dropped.
        let backup = format!("{DATABASE}.{SCHEMA}.{IDENTIFIER}__dbt_backup");
        assert_eq!(
            fixture.executed(),
            vec![
                ci_discovery_sql(),
                format!(
                    "-- get the standard backup name -- drop any pre-existing backup drop table if exists {backup} cascade ; -- use `render` to ensure that the fully qualified name is used alter table {RENDERED_RELATION} rename to {backup} ; {} ; -- get the standard backup name drop table if exists {backup} cascade",
                    ci_ddl("create", &ci_merge_body(CI_SQL))
                ),
            ],
            "create_or_alter={create_or_alter}"
        );
    }
}

#[test]
fn ci_requires_a_refresh_using_block() {
    let fixture = fixture(None, RemoteState::default());
    let local = LocalConfig {
        refresh_using: None,
        ..ci_local_config()
    };
    assert_render_error(
        render_ci(&fixture, &local, false),
        &fixture,
        "no `snowflake.refresh_using` config",
    );
}

#[test]
fn ci_requires_a_refresh_using_strategy() {
    let fixture = fixture(None, RemoteState::default());
    let local = LocalConfig {
        refresh_using: refresh_using(&[("strategy", Value::UNDEFINED)]),
        ..ci_local_config()
    };
    assert_render_error(
        render_ci(&fixture, &local, false),
        &fixture,
        "no `snowflake.refresh_using.strategy`",
    );
}

#[test]
fn ci_ignores_a_top_level_incremental_strategy() {
    let local = LocalConfig {
        incremental_strategy: Some("append"),
        ..ci_local_config()
    };
    assert_eq!(
        ci_create_ddl_for(&local),
        ci_ddl("create", &ci_merge_body(CI_SQL))
    );
}

#[test]
fn ci_falls_back_to_the_top_level_unique_key_and_merge_columns() {
    let local = LocalConfig {
        refresh_using: refresh_using(&[("unique_key", Value::UNDEFINED)]),
        unique_key: Some(Value::from("id")),
        merge_exclude_columns: Some(Value::from(vec!["is_deleted"])),
        ..ci_local_config()
    };

    let body = ci_merge_body_with(CI_ON_ID, Some(CI_UPDATE_SET_WITHOUT_IS_DELETED));
    assert_eq!(ci_create_ddl_for(&local), ci_ddl("create", &body));
}

#[test]
fn ci_refresh_using_unique_key_takes_precedence_over_top_level() {
    let local = LocalConfig {
        unique_key: Some(Value::from("amount")),
        ..ci_local_config()
    };
    assert_eq!(
        ci_create_ddl_for(&local),
        ci_ddl("create", &ci_merge_body(CI_SQL))
    );
}

#[test]
fn ci_rejects_unsupported_strategies() {
    for strategy in ["delete+insert", "microbatch", "insert_overwrite"] {
        let fixture = fixture(None, RemoteState::default());
        let local = LocalConfig {
            refresh_using: refresh_using(&[("strategy", Value::from(strategy))]),
            ..ci_local_config()
        };
        let needle = format!(
            "unsupported `snowflake.refresh_using.strategy` '{strategy}'. Supported strategies: 'merge', 'append'."
        );
        assert_render_error(render_ci(&fixture, &local, false), &fixture, &needle);
    }
}

#[test]
fn ci_merge_requires_a_unique_key() {
    let fixture = fixture(None, RemoteState::default());
    let local = LocalConfig {
        refresh_using: refresh_using(&[("unique_key", Value::UNDEFINED)]),
        ..ci_local_config()
    };
    assert_render_error(
        render_ci(&fixture, &local, false),
        &fixture,
        "requires `snowflake.refresh_using.unique_key`",
    );
}

#[test]
fn ci_delete_condition_cannot_reference_the_target_row() {
    let fixture = fixture(None, RemoteState::default());
    let local = LocalConfig {
        refresh_using: refresh_using(&[(
            "delete_condition",
            Value::from("dbt_internal_dest.is_deleted"),
        )]),
        ..ci_local_config()
    };
    assert_render_error(
        render_ci(&fixture, &local, false),
        &fixture,
        "not DBT_INTERNAL_DEST",
    );
}

#[test]
fn ci_hand_written_changes_is_discovered_unbounded_and_stored_as_written() {
    // Only the `changes()` macro's own text gets discovery's `at(offset => 0)`; CHANGES written
    // another way runs unbounded (a Snowflake beta build returned zero rows for it in a plain
    // SELECT).
    let fixture = fixture(None, RemoteState::default());
    let sql =
        "select o.id, o.amount from RAW.PUBLIC.ORDERS CHANGES ( INFORMATION => default ) as o";
    render_sql(&fixture, &ci_local_config(), sql, false, "apply").expect("CI DT should render");

    let executed = fixture.executed();
    assert_eq!(
        executed[0],
        format!(
            "create or replace temporary table {CI_TEMP_RELATION} as ( select * from ( {sql} ) limit 0 ) ;"
        )
    );
    assert_eq!(executed[1], ci_ddl("create", &ci_merge_body(sql)));
}

#[test]
fn ci_discovery_bounds_both_changes_modes() {
    let fixture = fixture(None, RemoteState::default());
    let sql = "select o.id, o.amount from RAW.PUBLIC.ORDERS changes(information => DEFAULT) as o join RAW.PUBLIC.ITEMS changes(information => APPEND_ONLY) as i on o.id = i.id";
    render_sql(&fixture, &ci_local_config(), sql, false, "apply").expect("CI DT should render");

    assert_eq!(
        fixture.executed()[0],
        format!(
            "create or replace temporary table {CI_TEMP_RELATION} as ( select * from ( select o.id, o.amount from RAW.PUBLIC.ORDERS changes(information => DEFAULT) at(offset => 0) as o join RAW.PUBLIC.ITEMS changes(information => APPEND_ONLY) at(offset => 0) as i on o.id = i.id ) limit 0 ) ;"
        )
    );
}

#[test]
fn ci_metadata_column_in_the_output_is_rejected() {
    const OUTPUTS: [&[(&str, &str)]; 3] = [
        &[("ID", "NUMBER(38,0)"), ("METADATA$ACTION", "VARCHAR(6)")],
        &[("ID", "NUMBER(38,0)"), ("METADATA$ISUPDATE", "BOOLEAN")],
        &[
            ("ID", "NUMBER(38,0)"),
            ("METADATA$ROW_ID", "VARCHAR(16777216)"),
        ],
    ];
    for columns in OUTPUTS {
        let name = columns[1].0;
        let fixture = fixture_with(
            None,
            RemoteState::default(),
            FixtureOptions {
                columns: Some(columns),
                ..Default::default()
            },
        );
        let err = render_ci(&fixture, &ci_local_config(), false).expect_err("must raise");
        assert!(
            format!("{err:?}").contains(&format!("outputs a column named {name}")),
            "got: {err:?}"
        );
        assert_eq!(
            fixture.executed(),
            vec![ci_discovery_sql()],
            "only discovery runs before the error"
        );
    }
}

#[test]
fn refresh_using_without_custom_incremental_raises() {
    let fixture = fixture(None, RemoteState::default());
    let local = LocalConfig {
        refresh_using: refresh_using(&[]),
        ..base_local_config()
    };
    assert_render_error(
        render_sql(&fixture, &local, MODEL_SQL, false, "apply"),
        &fixture,
        "only applies with refresh_mode='CUSTOM_INCREMENTAL'",
    );
}

#[test]
fn incremental_strategy_without_custom_incremental_builds_a_regular_dynamic_table() {
    let fixture = fixture(None, RemoteState::default());
    let local = LocalConfig {
        incremental_strategy: Some("merge"),
        ..base_local_config()
    };
    render_ok(&fixture, &local, false, "apply");

    assert_eq!(
        fixture.executed(),
        vec![format!(
            "create dynamic table {RENDERED_RELATION} target_lag = '1 minute' warehouse = WH refresh_mode = AUTO initialize = ON_CREATE scheduler = 'ENABLE' as ( {MODEL_SQL} )"
        )]
    );
}

#[test]
fn ci_cannot_be_an_iceberg_table() {
    let fixture = fixture(None, RemoteState::default());
    let built_in = Value::from_serialize(BTreeMap::from([("catalog_type", "BUILT_IN")]));
    fixture
        .harness
        .mock()
        .on("build_catalog_relation", move |_| Ok(built_in.clone()));
    assert_render_error(
        render_ci(&fixture, &ci_local_config(), false),
        &fixture,
        "dynamic Iceberg tables",
    );
}

#[test]
fn ci_strategy_is_case_insensitive() {
    let fixture = fixture(None, RemoteState::default());
    let local = LocalConfig {
        refresh_using: refresh_using(&[("strategy", Value::from("MERGE"))]),
        ..ci_local_config()
    };
    render_ci(&fixture, &local, false).expect("'MERGE' should be accepted");
    assert_eq!(
        fixture.executed()[1],
        ci_ddl("create", &ci_merge_body(CI_SQL))
    );
}

#[test]
fn ci_ephemeral_upstream_is_carried_into_discovery() {
    // Discovery runs the compiled SQL, so an ephemeral model's injected CTE comes along.
    let fixture = fixture(None, RemoteState::default());
    let sql = "with __dbt__cte__dim as (select 1 as id) select o.* from RAW.PUBLIC.ORDERS changes(information => DEFAULT) as o join __dbt__cte__dim as d on o.id = d.id";
    render_sql(&fixture, &ci_local_config(), sql, false, "apply").expect("CI DT should render");

    let executed = fixture.executed();
    assert_eq!(
        executed[0],
        format!(
            "create or replace temporary table {CI_TEMP_RELATION} as ( select * from ( with __dbt__cte__dim as (select 1 as id) select o.* from RAW.PUBLIC.ORDERS changes(information => DEFAULT) at(offset => 0) as o join __dbt__cte__dim as d on o.id = d.id ) limit 0 ) ;"
        )
    );
    assert_eq!(executed[1], ci_ddl("create", &ci_merge_body(sql)));
}

#[test]
fn ci_empty_run_leaves_the_changes_macro_form_alone() {
    // `{{ changes() }}` renders its own empty form; only discovery's start point is added.
    let fixture = fixture(None, RemoteState::default());
    let sql = "select o.id from (select * from RAW.PUBLIC.ORDERS changes(information => DEFAULT) limit 0) as o";
    render_run(&fixture, &ci_local_config(), sql, false, "apply", true)
        .expect("CI DT should render");

    let executed = fixture.executed();
    assert_eq!(
        executed[0],
        format!(
            "create or replace temporary table {CI_TEMP_RELATION} as ( select * from ( select o.id from (select * from RAW.PUBLIC.ORDERS changes(information => DEFAULT) at(offset => 0) limit 0) as o ) limit 0 ) ;"
        )
    );
    assert_eq!(executed[1], ci_ddl("create", &ci_merge_body(sql)));
}

#[test]
fn ci_merge_update_columns_narrow_the_update() {
    let local = LocalConfig {
        refresh_using: refresh_using(&[("merge_update_columns", Value::from(vec!["amount"]))]),
        ..ci_local_config()
    };

    let body = ci_merge_body_with(
        CI_ON_ID,
        Some("update set amount = DBT_INTERNAL_SOURCE.amount"),
    );
    assert_eq!(ci_create_ddl_for(&local), ci_ddl("create", &body));
}

#[test]
fn ci_merge_exclude_columns_are_not_updated() {
    let local = LocalConfig {
        refresh_using: refresh_using(&[("merge_exclude_columns", Value::from(vec!["is_deleted"]))]),
        ..ci_local_config()
    };

    let body = ci_merge_body_with(CI_ON_ID, Some(CI_UPDATE_SET_WITHOUT_IS_DELETED));
    assert_eq!(ci_create_ddl_for(&local), ci_ddl("create", &body));
}

#[test]
fn ci_merge_update_and_exclude_columns_together_raise() {
    let fixture = fixture(None, RemoteState::default());
    let local = LocalConfig {
        refresh_using: refresh_using(&[
            ("merge_update_columns", Value::from(vec!["amount"])),
            ("merge_exclude_columns", Value::from(vec!["is_deleted"])),
        ]),
        ..ci_local_config()
    };
    let err = render_ci(&fixture, &local, false).expect_err("must raise");
    assert!(
        format!("{err:?}").contains("merge_update_columns and merge_exclude_columns"),
        "got: {err:?}"
    );
}

#[test]
fn ci_rejects_immutable_where() {
    // Snowflake: "Unsupported feature Immutability constraint on Dynamic Table with REFRESH USING".
    let fixture = fixture(None, RemoteState::default());
    let local = LocalConfig {
        immutable_where: Some("id < 100".to_string()),
        ..ci_local_config()
    };
    assert_render_error(
        render_ci(&fixture, &local, false),
        &fixture,
        "does not support on a custom incremental dynamic table",
    );
}

#[test]
fn ci_rejects_frozen_where() {
    let fixture = fixture(None, RemoteState::default());
    let local = LocalConfig {
        frozen_where: Some("id < 100".to_string()),
        ..ci_local_config()
    };
    assert_render_error(
        render_ci(&fixture, &local, false),
        &fixture,
        "sets `frozen_where`, which Snowflake does not support on a custom incremental",
    );
}

#[test]
fn ci_backfills_without_a_frozen_region() {
    // A custom incremental dynamic table cannot have a frozen region, and Snowflake backfills it
    // without one.
    let fixture = fixture(None, RemoteState::default());
    let local = LocalConfig {
        backfill_from: Some("src_hist".to_string()),
        execute_as_user: Some("svc".to_string()),
        ..ci_append_local_config()
    };
    render_ci(&fixture, &local, false).expect("CI DT should render");

    assert_eq!(
        fixture.executed()[1],
        ci_ddl("create", &ci_append_body(CI_SQL)).replace(
            " refresh using (",
            " backfill from TEST_DB.TEST_SCHEMA.src_hist execute as user svc refresh using ("
        )
    );
}

#[test]
fn ci_renders_execute_as_user_and_row_timestamp_before_refresh_using() {
    // Snowflake's CREATE DYNAMIC TABLE takes both clauses before either body, `AS <query>` or
    // `REFRESH USING (<dml>)`.
    let fixture = fixture(None, RemoteState::default());
    let local = LocalConfig {
        execute_as_user: Some("svc".to_string()),
        use_secondary_roles: Some(StringOrArrayOfStrings::String("ALL".to_string())),
        row_timestamp: Some(true),
        ..ci_append_local_config()
    };
    render_ci(&fixture, &local, false).expect("CI DT should render");

    assert_eq!(
        fixture.executed()[1],
        ci_ddl("create", &ci_append_body(CI_SQL)).replace(
            " refresh using (",
            " execute as user svc use secondary roles ALL row_timestamp = true refresh using ("
        )
    );
}

#[test]
fn ci_append_empty_run_stores_the_zero_row_body() {
    // Under `--empty`, `changes()` renders its `limit 0` form, and that form is what the CI DT stores:
    // it reads no rows until `--full-refresh` rebuilds it with the normal body.
    let fixture = fixture(None, RemoteState::default());
    let empty_sql = "select o.id, o.amount, o.METADATA$ACTION = 'DELETE' as is_deleted from (select * from RAW.PUBLIC.ORDERS changes(information => APPEND_ONLY) limit 0) as o";
    render_run(
        &fixture,
        &ci_append_local_config(),
        empty_sql,
        false,
        "apply",
        true,
    )
    .expect("CI DT should render");

    assert!(
        fixture.executed()[0]
            .contains("changes(information => APPEND_ONLY) at(offset => 0) limit 0"),
        "discovery starts the change source now, keeping the limit 0 form, got: {}",
        fixture.executed()[0]
    );
    assert_eq!(
        fixture.executed()[1],
        ci_ddl("create", &ci_append_body(empty_sql))
    );
}

#[test]
fn ci_append_quotes_mixed_case_and_reserved_column_names() {
    let fixture = fixture_with(
        None,
        RemoteState::default(),
        FixtureOptions {
            columns: Some(&[("Order Id", "NUMBER(38,0)"), ("select", "VARCHAR")]),
            ..Default::default()
        },
    );
    let sql = "select 1 as \"Order Id\", 'x' as \"select\" from RAW.PUBLIC.ORDERS";
    render_sql(&fixture, &ci_append_local_config(), sql, false, "apply")
        .expect("CI DT should render");

    assert!(
        fixture.executed()[1].contains(&format!(
            "insert into SELF (\"Order Id\", \"select\") {sql}"
        )),
        "the insert must quote each discovered column, got: {}",
        fixture.executed()[1]
    );
}

// ---------------------------------------------------------------------------
// strategy 'append'
// ---------------------------------------------------------------------------

#[test]
fn ci_append_create_discovers_columns_and_stores_an_insert_body() {
    let fixture = fixture(None, RemoteState::default());
    render_ci(&fixture, &ci_append_local_config(), false).expect("CI DT should render");

    assert_eq!(
        fixture.executed(),
        vec![
            ci_discovery_sql(),
            ci_ddl("create", &ci_append_body(CI_SQL))
        ],
        "an append build discovers the columns like merge, then inserts them by name"
    );
}

#[test]
fn ci_append_body_matches_across_create_replace_and_create_or_alter() {
    let created = fixture(None, RemoteState::default());
    render_ci(&created, &ci_append_local_config(), false).expect("create should render");
    let replaced = fixture(Some(RelationType::DynamicTable), ci_matching_remote_state());
    render_ci(&replaced, &ci_append_local_config(), true).expect("full refresh should render");
    let synced = ci_create_or_alter_fixture(ci_matching_remote_state());
    render_ci(&synced, &ci_append_local_config(), false).expect("create or alter should render");

    assert_eq!(
        replaced.executed(),
        vec![
            ci_discovery_sql(),
            ci_ddl("create or replace", &ci_append_body(CI_SQL))
        ],
        "--full-refresh rediscovers the columns and replaces the CI DT"
    );
    let created_body = raw_refresh_using_body(&created.executed_raw()[1]);
    assert_eq!(
        raw_refresh_using_body(&replaced.executed_raw()[1]),
        created_body
    );
    assert_eq!(
        raw_refresh_using_body(&synced.executed_raw()[1]),
        created_body
    );
}

#[test]
fn ci_append_model_starting_with_a_cte_follows_the_column_list() {
    // An insert can carry a WITH, so the model SQL goes in unwrapped.
    let fixture = fixture(None, RemoteState::default());
    let sql = "with deleted as (select * from RAW.PUBLIC.USERS changes(information => DEFAULT) where METADATA$ACTION = 'DELETE') select * from deleted";
    render_sql(&fixture, &ci_append_local_config(), sql, false, "apply")
        .expect("CI DT should render");

    assert_eq!(
        fixture.executed()[1],
        ci_ddl("create", &ci_append_body(sql))
    );
}

#[test]
fn ci_append_rejects_a_delete_condition() {
    let fixture = fixture(None, RemoteState::default());
    let local = LocalConfig {
        refresh_using: append_refresh_using(&[(
            "delete_condition",
            Value::from("DBT_INTERNAL_SOURCE.is_deleted"),
        )]),
        ..ci_local_config()
    };
    assert_render_error(
        render_ci(&fixture, &local, false),
        &fixture,
        "an append has no delete step",
    );
}

#[test]
fn ci_append_ignores_the_merge_options() {
    // As for an incremental append: a model can move from merge to append without editing these,
    // in the block or at the top level.
    let fixture = fixture(None, RemoteState::default());
    let local = LocalConfig {
        refresh_using: append_refresh_using(&[
            ("unique_key", Value::from("id")),
            ("merge_update_columns", Value::from(vec!["amount"])),
        ]),
        unique_key: Some(Value::from("id")),
        merge_exclude_columns: Some(Value::from(vec!["is_deleted"])),
        ..ci_local_config()
    };
    render_ci(&fixture, &local, false).expect("merge options must not fail an append");

    assert_eq!(
        fixture.executed()[1],
        ci_ddl("create", &ci_append_body(CI_SQL))
    );
}

// ---------------------------------------------------------------------------
// With `snowflake_dynamic_table_create_or_alter` on
// ---------------------------------------------------------------------------

fn ci_create_or_alter_fixture(remote: RemoteState) -> Fixture {
    fixture_with(
        Some(RelationType::DynamicTable),
        remote,
        FixtureOptions {
            create_or_alter: true,
            ..Default::default()
        },
    )
}

/// The `create or alter` DDL for a CI DT with `target_lag`. `initialize` is create-time only, so
/// CREATE OR ALTER omits it.
fn ci_create_or_alter_ddl(target_lag: &str, body: &str) -> String {
    format!(
        "create or alter dynamic table {RENDERED_RELATION} {CI_COLUMNS_DDL} target_lag = '{target_lag}' warehouse = WH refresh_mode = CUSTOM_INCREMENTAL scheduler = 'ENABLE' refresh using ( {body} )"
    )
}

#[test]
fn ci_create_or_alter_syncs_the_definition_in_place() {
    // A SQL edit deploys without --full-refresh: the body is re-declared on every run.
    let fixture = ci_create_or_alter_fixture(ci_matching_remote_state());
    render_ci(&fixture, &ci_local_config(), false).expect("CI DT should render");

    assert_eq!(
        fixture.executed(),
        vec![
            ci_discovery_sql(),
            ci_create_or_alter_ddl("1 minute", &ci_merge_body(CI_SQL))
        ]
    );
    assert_eq!(fixture.describe_calls(), 1);
}

#[test]
fn ci_create_or_alter_applies_config_changes_with_the_definition() {
    let fixture = ci_create_or_alter_fixture(ci_matching_remote_state());
    let local = LocalConfig {
        target_lag: Some("5 minutes".to_string()),
        ..ci_local_config()
    };
    render_ci(&fixture, &local, false).expect("CI DT should render");

    assert_eq!(
        fixture.executed(),
        vec![
            ci_discovery_sql(),
            ci_create_or_alter_ddl("5 minutes", &ci_merge_body(CI_SQL))
        ]
    );
}

#[test]
fn ci_create_or_alter_deploys_a_refresh_using_change_in_place() {
    // A `unique_key` or `delete_condition` change is a definition change: CREATE OR ALTER applies
    // it to the changes after it, over rows merged under the old settings. --full-refresh rebuilds.
    let fixture = ci_create_or_alter_fixture(ci_matching_remote_state());
    let local = LocalConfig {
        refresh_using: refresh_using(&[("unique_key", Value::from(vec!["id", "amount"]))]),
        ..ci_local_config()
    };
    render_ci(&fixture, &local, false).expect("CI DT should render");

    let body = ci_merge_body_with(
        "DBT_INTERNAL_DEST.id = DBT_INTERNAL_SOURCE.id and DBT_INTERNAL_DEST.amount = DBT_INTERNAL_SOURCE.amount",
        Some(CI_UPDATE_SET),
    );
    assert_eq!(
        fixture.executed(),
        vec![
            ci_discovery_sql(),
            ci_create_or_alter_ddl("1 minute", &body)
        ]
    );
}

#[test]
fn ci_create_or_alter_body_matches_create_and_replace_byte_for_byte() {
    // Snowflake compares the stored definition literally, so CREATE OR ALTER must send the exact
    // `refresh using (...)` text CREATE and CREATE OR REPLACE stored.
    let created = fixture(None, RemoteState::default());
    render_ci(&created, &ci_local_config(), false).expect("create should render");
    let replaced = fixture(Some(RelationType::DynamicTable), ci_matching_remote_state());
    render_ci(&replaced, &ci_local_config(), true).expect("replace should render");
    let synced = ci_create_or_alter_fixture(ci_matching_remote_state());
    render_ci(&synced, &ci_local_config(), false).expect("create or alter should render");

    let created_body = raw_refresh_using_body(&created.executed_raw()[1]);
    assert_eq!(
        raw_refresh_using_body(&replaced.executed_raw()[1]),
        created_body
    );
    assert_eq!(
        raw_refresh_using_body(&synced.executed_raw()[1]),
        created_body
    );
}

#[test]
fn ci_create_or_alter_switch_replaces_in_both_directions() {
    // CREATE OR ALTER can't convert between a regular and a CI DT (002008): the refresh_mode change
    // requires a rebuild, so both directions replace, as with the flag off.
    let to_ci = ci_create_or_alter_fixture(RemoteState {
        refresh_mode: Some("INCREMENTAL".to_string()),
        ..matching_remote_state()
    });
    render_ci(&to_ci, &ci_local_config(), false).expect("switch should render");
    assert_eq!(
        to_ci.executed(),
        vec![
            ci_discovery_sql(),
            ci_ddl("create or replace", &ci_merge_body(CI_SQL))
        ]
    );

    let to_regular = ci_create_or_alter_fixture(ci_matching_remote_state());
    render_ok(&to_regular, &base_local_config(), false, "apply");
    assert_eq!(
        to_regular.executed(),
        vec![format!(
            "create or replace dynamic table {RENDERED_RELATION} target_lag = '1 minute' warehouse = WH refresh_mode = AUTO initialize = ON_CREATE scheduler = 'ENABLE' as ( {MODEL_SQL} )"
        )]
    );
}

#[test]
fn ci_create_or_alter_redeclares_an_append_body_in_place() {
    // With the flag on, an append CI DT is re-declared with CREATE OR ALTER, not replaced: the
    // strategy is part of the body, which isn't diffed.
    let fixture = ci_create_or_alter_fixture(ci_matching_remote_state());
    render_ci(&fixture, &ci_append_local_config(), false).expect("CI DT should render");

    assert_eq!(
        fixture.executed(),
        vec![
            ci_discovery_sql(),
            ci_create_or_alter_ddl("1 minute", &ci_append_body(CI_SQL))
        ]
    );
}

/// The `create or alter` DDL for an append CI DT whose discovered columns are `column_names`, with
/// `column_defs` as its declared `name type` list.
fn ci_append_create_or_alter_ddl(column_defs: &str, column_names: &str, sql: &str) -> String {
    format!(
        "create or alter dynamic table {RENDERED_RELATION} ({column_defs}) target_lag = '1 minute' warehouse = WH refresh_mode = CUSTOM_INCREMENTAL scheduler = 'ENABLE' refresh using ( insert into SELF ({column_names}) {sql} )"
    )
}

/// The model after a column is added: its body returns `CAMPAIGN_ID` too.
const ADD_COLUMN_SQL: &str = "select o.id, o.amount, o.campaign_id from RAW.PUBLIC.ORDERS changes(information => APPEND_ONLY) as o";
/// The model after a column is dropped: its body no longer returns `IS_DELETED`.
const DROP_COLUMN_SQL: &str =
    "select o.id, o.amount from RAW.PUBLIC.ORDERS changes(information => APPEND_ONLY) as o";

#[test]
fn ci_create_or_alter_adds_a_column_to_an_append_ci_dt() {
    // The discovered columns come from the model, not the live table: an added column is declared
    // with the body, and the rows already appended keep NULL in it.
    let fixture = fixture_with(
        Some(RelationType::DynamicTable),
        ci_matching_remote_state(),
        FixtureOptions {
            create_or_alter: true,
            columns: Some(&[
                ("ID", "NUMBER(38,0)"),
                ("AMOUNT", "NUMBER(38,2)"),
                ("CAMPAIGN_ID", "NUMBER(38,0)"),
            ]),
            ..Default::default()
        },
    );
    render_sql(
        &fixture,
        &ci_append_local_config(),
        ADD_COLUMN_SQL,
        false,
        "apply",
    )
    .expect("CI DT should render");

    assert_eq!(
        fixture.executed()[1],
        ci_append_create_or_alter_ddl(
            r#""ID" NUMBER(38,0), "AMOUNT" NUMBER(38,2), "CAMPAIGN_ID" NUMBER(38,0)"#,
            r#""ID", "AMOUNT", "CAMPAIGN_ID""#,
            ADD_COLUMN_SQL,
        )
    );
}

#[test]
fn ci_create_or_alter_drops_a_column_from_an_append_ci_dt() {
    // A column the model no longer returns is dropped in place, as for merge.
    let fixture = fixture_with(
        Some(RelationType::DynamicTable),
        ci_matching_remote_state(),
        FixtureOptions {
            create_or_alter: true,
            columns: Some(&[("ID", "NUMBER(38,0)"), ("AMOUNT", "NUMBER(38,2)")]),
            ..Default::default()
        },
    );
    render_sql(
        &fixture,
        &ci_append_local_config(),
        DROP_COLUMN_SQL,
        false,
        "apply",
    )
    .expect("CI DT should render");

    assert_eq!(
        fixture.executed()[1],
        ci_append_create_or_alter_ddl(
            r#""ID" NUMBER(38,0), "AMOUNT" NUMBER(38,2)"#,
            r#""ID", "AMOUNT""#,
            DROP_COLUMN_SQL,
        )
    );
}

#[test]
fn ci_create_or_alter_switches_append_to_merge_in_place() {
    // The remote state carries no strategy, so this is the same path as any body edit: the merge
    // body is declared with CREATE OR ALTER, with the unique_key the merge needs.
    let fixture = ci_create_or_alter_fixture(ci_matching_remote_state());
    render_ci(&fixture, &ci_local_config(), false).expect("CI DT should render");

    assert_eq!(
        fixture.executed(),
        vec![
            ci_discovery_sql(),
            ci_create_or_alter_ddl("1 minute", &ci_merge_body(CI_SQL))
        ]
    );
}
