use crate::io_args::EvalArgs;
use crate::tracing::dbt_init::create_tracing_subcriber_with_layer;
use crate::tracing::emit::{create_info_span, create_root_info_span};
use crate::tracing::invocation::{create_invocation_attributes, current_invocation_id};
use dbt_tracing::TelemetryOutputFlags;
use dbt_tracing::test_support::mocks::{MockDynSpanEvent, test_data_layer};
use tracing::level_filters::LevelFilter;

fn mock_span(name: &str) -> MockDynSpanEvent {
    MockDynSpanEvent {
        name: name.to_string(),
        flags: TelemetryOutputFlags::ALL,
        ..Default::default()
    }
}

#[test]
fn current_invocation_id_reads_the_invocation_root_span() {
    let invocation_id = uuid::Uuid::now_v7();
    let subscriber = create_tracing_subcriber_with_layer(
        LevelFilter::TRACE,
        test_data_layer(
            invocation_id.as_u128(),
            None,
            false,
            std::iter::empty(),
            std::iter::empty(),
        ),
    );

    let mut eval_args = EvalArgs::default();
    eval_args.io.invocation_id = invocation_id;

    tracing::subscriber::with_default(subscriber, || {
        assert_eq!(current_invocation_id(), None);

        let invocation_span =
            create_root_info_span(create_invocation_attributes("dbt-test", &eval_args));
        invocation_span.in_scope(|| {
            assert_eq!(current_invocation_id(), Some(invocation_id.to_string()));

            create_info_span(mock_span("child")).in_scope(|| {
                assert_eq!(current_invocation_id(), Some(invocation_id.to_string()));
            });
        });
    });
}

#[test]
fn current_invocation_id_is_none_under_a_non_invocation_root() {
    let subscriber = create_tracing_subcriber_with_layer(
        LevelFilter::TRACE,
        test_data_layer(0, None, false, std::iter::empty(), std::iter::empty()),
    );

    tracing::subscriber::with_default(subscriber, || {
        create_root_info_span(mock_span("root")).in_scope(|| {
            assert_eq!(current_invocation_id(), None);
        });
    });
}
