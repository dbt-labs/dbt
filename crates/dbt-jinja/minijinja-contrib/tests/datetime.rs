#![cfg(all(feature = "datetime", feature = "timezone"))]

use minijinja::context;
use similar_asserts::assert_eq;
use time::format_description::well_known::Iso8601;

#[test]
fn test_datetimeformat() {
    let mut env = minijinja::Environment::new();
    env.add_global("TIMEZONE", "Europe/Vienna");
    env.add_global("DATETIME_FORMAT", "[hour]:[minute]");
    minijinja_contrib::add_to_environment(&mut env);

    let expr = env
        .compile_expression("1687624642.5|datetimeformat(format=format)")
        .unwrap();

    assert_eq!(
        expr.eval(context!(format => "short"), &[])
            .unwrap()
            .to_string(),
        "2023-06-24 18:37"
    );
    assert_eq!(
        expr.eval(context!(format => "medium"), &[])
            .unwrap()
            .to_string(),
        "Jun 24 2023 18:37"
    );
    assert_eq!(
        expr.eval(context!(format => "long"), &[])
            .unwrap()
            .to_string(),
        "June 24 2023 18:37:22"
    );
    assert_eq!(
        expr.eval(context!(format => "full"), &[])
            .unwrap()
            .to_string(),
        "Saturday, June 24 2023 18:37:22.5"
    );
    assert_eq!(
        expr.eval(context!(format => "unix"), &[])
            .unwrap()
            .to_string(),
        "1687624642"
    );
    assert_eq!(
        expr.eval(context!(format => "iso"), &[])
            .unwrap()
            .to_string(),
        "2023-06-24T18:37:22+02:00"
    );

    let expr = env
        .compile_expression("1687624642|datetimeformat(tz='Europe/Moscow')")
        .unwrap();
    assert_eq!(expr.eval((), &[]).unwrap().to_string(), "19:37");
}

#[test]
fn test_datetimeformat_iso_negative() {
    let mut env = minijinja::Environment::new();
    env.add_global("TIMEZONE", "America/Chicago");
    minijinja_contrib::add_to_environment(&mut env);

    let expr = env
        .compile_expression("1687624642.5|datetimeformat(format='iso')")
        .unwrap();
    assert_eq!(
        expr.eval((), &[]).unwrap().to_string(),
        "2023-06-24T11:37:22-05:00"
    )
}

#[test]
fn test_datetimeformat_time_rs() {
    let mut env = minijinja::Environment::new();
    env.add_global("TIMEZONE", "Europe/Vienna");
    env.add_global("DATETIME_FORMAT", "[hour]:[minute]");
    minijinja_contrib::add_to_environment(&mut env);

    let expr = env
        .compile_expression("d|datetimeformat(format=format)")
        .unwrap();

    let d = time::OffsetDateTime::from_unix_timestamp(1687624642).unwrap();
    assert_eq!(
        expr.eval(context!(d, format => "short"), &[])
            .unwrap()
            .to_string(),
        "2023-06-24 18:37"
    );
}

#[test]
fn test_datetimeformat_chrono() {
    let mut env = minijinja::Environment::new();
    env.add_global("TIMEZONE", "Europe/Vienna");
    env.add_global("DATETIME_FORMAT", "[hour]:[minute]");
    minijinja_contrib::add_to_environment(&mut env);

    let expr = env
        .compile_expression("d|datetimeformat(format=format)")
        .unwrap();

    let d = chrono::DateTime::parse_from_rfc3339("2023-06-24T16:37:00Z").unwrap();
    assert_eq!(
        expr.eval(context!(d, format => "short"), &[])
            .unwrap()
            .to_string(),
        "2023-06-24 18:37"
    );
}

#[test]
fn test_dateformat() {
    let mut env = minijinja::Environment::new();
    env.add_global("TIMEZONE", "Europe/Vienna");
    env.add_global("DATE_FORMAT", "[year]-[month]");
    minijinja_contrib::add_to_environment(&mut env);

    let expr = env
        .compile_expression("1687624642.5|dateformat(format=format)")
        .unwrap();

    assert_eq!(
        expr.eval(context!(format => "short"), &[])
            .unwrap()
            .to_string(),
        "2023-06-24"
    );
    assert_eq!(
        expr.eval(context!(format => "medium"), &[])
            .unwrap()
            .to_string(),
        "Jun 24 2023"
    );
    assert_eq!(
        expr.eval(context!(format => "long"), &[])
            .unwrap()
            .to_string(),
        "June 24 2023"
    );
    assert_eq!(
        expr.eval(context!(format => "full"), &[])
            .unwrap()
            .to_string(),
        "Saturday, June 24 2023"
    );

    let expr = env
        .compile_expression("1687624642|dateformat(tz='Europe/Moscow')")
        .unwrap();
    assert_eq!(expr.eval((), &[]).unwrap().to_string(), "2023-06");
}

#[test]
fn test_dateformat_time_rs() {
    let mut env = minijinja::Environment::new();
    env.add_global("TIMEZONE", "Europe/Vienna");
    env.add_global("DATE_FORMAT", "[year]-[month]");
    minijinja_contrib::add_to_environment(&mut env);

    let expr = env
        .compile_expression("d|dateformat(format=format)")
        .unwrap();

    let d = time::Date::from_ordinal_date(2023, 42).unwrap();
    assert_eq!(
        expr.eval(context!(d, format => "short"), &[])
            .unwrap()
            .to_string(),
        "2023-02-11"
    );
}

#[test]
fn test_dateformat_chrono_rs() {
    let mut env = minijinja::Environment::new();
    env.add_global("TIMEZONE", "Europe/Vienna");
    env.add_global("DATE_FORMAT", "[year]-[month]");
    minijinja_contrib::add_to_environment(&mut env);

    let expr = env
        .compile_expression("d|dateformat(format=format)")
        .unwrap();

    let d = chrono::NaiveDate::from_num_days_from_ce_opt(739073);
    assert_eq!(
        expr.eval(context!(d, format => "short"), &[])
            .unwrap()
            .to_string(),
        "2024-07-06"
    );

    assert_eq!(
        expr.eval(context!(d => "2024-07-06", format => "short"), &[])
            .unwrap()
            .to_string(),
        "2024-07-06"
    );
}

#[test]
fn test_datetime_format_naive() {
    let mut env = minijinja::Environment::new();
    minijinja_contrib::add_to_environment(&mut env);

    let d = time::Date::from_calendar_date(2024, time::Month::January, 18)
        .unwrap()
        .with_hms(0, 1, 2)
        .unwrap();

    let expr = env
        .compile_expression("d|datetimeformat(format=format, tz='Europe/Brussels')")
        .unwrap();
    assert_eq!(
        expr.eval(
            context!(d => d.format(&Iso8601::DATE_TIME).unwrap(), format => "iso"),
            &[]
        )
        .unwrap()
        .to_string(),
        "2024-01-18T00:01:02+01:00"
    );
    assert_eq!(
        expr.eval(context!(d, format => "iso"), &[])
            .unwrap()
            .to_string(),
        "2024-01-18T00:01:02+01:00"
    );
}

#[test]
fn test_timeformat() {
    let mut env = minijinja::Environment::new();
    env.add_global("TIMEZONE", "Europe/Vienna");
    env.add_global("TIME_FORMAT", "[hour]:[minute]");
    minijinja_contrib::add_to_environment(&mut env);

    let expr = env
        .compile_expression("1687624642.5|timeformat(format=format)")
        .unwrap();

    assert_eq!(
        expr.eval(context!(format => "short"), &[])
            .unwrap()
            .to_string(),
        "18:37"
    );
    assert_eq!(
        expr.eval(context!(format => "medium"), &[])
            .unwrap()
            .to_string(),
        "18:37"
    );
    assert_eq!(
        expr.eval(context!(format => "long"), &[])
            .unwrap()
            .to_string(),
        "18:37:22"
    );
    assert_eq!(
        expr.eval(context!(format => "full"), &[])
            .unwrap()
            .to_string(),
        "18:37:22.5"
    );
    assert_eq!(
        expr.eval(context!(format => "unix"), &[])
            .unwrap()
            .to_string(),
        "1687624642"
    );
    assert_eq!(
        expr.eval(context!(format => "iso"), &[])
            .unwrap()
            .to_string(),
        "2023-06-24T18:37:22+02:00"
    );

    let expr = env
        .compile_expression("1687624642|timeformat(tz='Europe/Moscow')")
        .unwrap();
    assert_eq!(expr.eval((), &[]).unwrap().to_string(), "19:37");
}

/// Regression test for https://github.com/dbt-labs/dbt-core/issues/17318:
/// `min`, `max` and `sort` ordered `datetime` objects by object identity
/// instead of by value.
#[test]
fn test_min_max_sort_naive_datetimes() {
    let mut env = minijinja::Environment::new();
    minijinja_contrib::add_to_environment(&mut env);

    const SETUP: &str = concat!(
        "{% set d = modules.datetime.datetime %}",
        "{% set xs = [d(2026, 11, 25, 0, 48, 58), d(2026, 11, 25, 0, 48, 43),",
        " d(2026, 11, 25, 0, 48, 55), d(2026, 11, 25, 0, 48, 10), d(2026, 11, 25, 0, 48, 30)] %}",
    );

    let cases = [
        ("min", "{{ (xs | min).isoformat() }}", "2026-11-25T00:48:10"),
        ("max", "{{ (xs | max).isoformat() }}", "2026-11-25T00:48:58"),
        (
            "sort",
            "{% for x in xs | sort %}{{ x.isoformat() }};{% endfor %}",
            concat!(
                "2026-11-25T00:48:10;2026-11-25T00:48:30;2026-11-25T00:48:43;",
                "2026-11-25T00:48:55;2026-11-25T00:48:58;",
            ),
        ),
        ("lt", "{{ xs[1] < xs[0] }}", "True"),
    ];

    for (name, template, expected) in cases {
        let rendered = env
            .render_str(&format!("{SETUP}{template}"), context! {}, &[])
            .unwrap();
        assert_eq!(rendered, expected, "case {name}");
    }
}

#[test]
fn test_sort_aware_datetimes_compares_by_instant() {
    let mut env = minijinja::Environment::new();
    minijinja_contrib::add_to_environment(&mut env);

    // A later instant must sort after an earlier one even when its
    // wall-clock reading is larger in local time. Mixing a fixed-offset
    // timezone (`datetime.timezone.utc`) with pytz timezones also exercises
    // the cross-type comparison by UTC instant.
    let rendered = env
        .render_str(
            concat!(
                "{% set dt = modules.datetime.datetime %}",
                "{% set utc = modules.pytz.utc %}",
                "{% set futc = modules.datetime.timezone.utc %}",
                "{% set berlin = modules.pytz.timezone('Europe/Berlin') %}",
                "{% set xs = [dt(2026, 11, 25, 12, 0, 0, tzinfo=berlin),",
                " dt(2026, 11, 25, 10, 30, 0, tzinfo=futc), dt(2026, 11, 25, 9, 0, 0, tzinfo=utc)] %}",
                "{% for x in xs | sort %}{{ x.isoformat() }};{% endfor %}",
            ),
            context! {},
            &[],
        )
        .unwrap();

    // 09:00 UTC < 10:30 UTC < 12:00 Berlin (11:00 UTC)
    let expected = [
        "2026-11-25T09:00:00+00:00;",
        "2026-11-25T10:30:00+00:00;",
        "2026-11-25T12:00:00+01:00;",
    ]
    .concat();
    assert_eq!(rendered, expected);
}
