use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use dbt_common::{FsResult, io_args::StaticAnalysisKind, stats::NodeStatus};
use dbt_dag::schedule::Schedule;
use dbt_schema_store::CanonicalFqn;
use dbt_schemas::schemas::{
    InternalDbtNodeAttributes, IntrospectionKind, Nodes, profiles::Execute,
    properties::UnitTestOverrides, telemetry::NodeType,
};
use dbt_tasks_core::{
    RunTasksArgs,
    context::TaskRunnerCtx,
    render_task_hooks::RenderTaskHooks,
    run_task_hooks::RunTaskHooks,
    show_task_hooks::ShowTaskHooks,
    static_analysis_buckets::StaticAnalysisBuckets,
    task::{TP, Task, TaskResult, TasksForNode},
    test_aggregation::{GenericTestAggregation, GenericTestGroup},
};
use dbt_tasks_sa::{
    graph::{GraphBuilder, print_task_graph},
    injected::InjectedRuns,
    schema_hydrator::NoopStaticAnalysisBuckets,
    task::TasksForNodeFactory,
};

type NodeAttr = Arc<dyn InternalDbtNodeAttributes>;
type TaskFut<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = FsResult<NodeStatus>> + Send + 'a>>;
struct StubTask(String, TP);
impl Task for StubTask {
    fn run_task<'a>(&'a self, _: &'a mut TaskRunnerCtx) -> TaskFut<'a> {
        unreachable!()
    }
    fn resource_type(&self) -> NodeType {
        NodeType::Model
    }
    fn task_type(&self) -> &str {
        match self.1 {
            TP::Render => "render",
            TP::Analyze => "analyze",
            TP::Run => "run",
            _ => unreachable!(),
        }
    }
    fn work_node_id(&self) -> &str {
        &self.0
    }
    fn dbt_nodes(&self) -> Vec<NodeAttr> {
        Vec::new()
    }
    fn task_phase(&self) -> Option<TP> {
        Some(self.1)
    }
}

struct StubFactory;
impl TasksForNodeFactory for StubFactory {
    fn tasks_for_generic_test_group(&self, _: &[TP], _: &Arc<GenericTestGroup>) -> TasksForNode {
        unreachable!()
    }
    fn runnable_task(&self, _: &str, _: &Nodes, _: &[TP], _: Execute) -> Option<NodeAttr> {
        unreachable!()
    }
    fn analyze_task(
        &self,
        _: NodeAttr,
        _: Option<std::sync::mpsc::Receiver<TaskResult>>,
        _: Option<std::sync::mpsc::SyncSender<TaskResult>>,
    ) -> Option<Arc<dyn Task>> {
        unreachable!()
    }
    fn analyzeable_task(&self, _: &Nodes, _: &str, _: &[TP]) -> Option<NodeAttr> {
        unreachable!()
    }
    fn create_show_task_hooks(&self) -> Arc<dyn ShowTaskHooks> {
        unreachable!()
    }
    fn create_render_task_hooks(&self) -> Arc<dyn RenderTaskHooks> {
        unreachable!()
    }
    fn create_run_task_hooks(&self) -> Arc<dyn RunTaskHooks> {
        unreachable!()
    }
    fn tasks_for_node(
        &self,
        id: &str,
        _: &Nodes,
        _: &Schedule<String>,
        _: Execute,
        phases: &[TP],
        _: Option<&GenericTestAggregation>,
        _: Option<&UnitTestOverrides>,
        _: &HashMap<String, HashSet<String>>,
    ) -> TasksForNode {
        let mk = |p| {
            phases
                .contains(&p)
                .then(|| Arc::new(StubTask(id.into(), p)) as _)
        };
        TasksForNode {
            renderable: mk(TP::Render),
            analyzeable: mk(TP::Analyze),
            runnable: mk(TP::Run),
            showable: None,
        }
    }
}

#[derive(Default)]
struct StubBuckets(
    &'static [&'static str],
    &'static [(&'static str, IntrospectionKind)],
    HashMap<CanonicalFqn, String>,
);
impl StaticAnalysisBuckets for StubBuckets {
    fn global_static_analysis(&self) -> Option<StaticAnalysisKind> {
        None
    }
    fn deferred_unique_ids(&self) -> &HashMap<CanonicalFqn, String> {
        &self.2
    }
    fn in_off_closure(&self, id: &str) -> bool {
        self.0.contains(&id)
    }
    fn in_baseline_closure(&self, _: &str) -> bool {
        false
    }
    fn in_dynamic_closure(&self, id: &str) -> bool {
        self.1.iter().any(|(n, _)| *n == id)
    }
    fn dynamic_node(&self, id: &str) -> Option<IntrospectionKind> {
        self.1.iter().find(|(n, _)| *n == id).map(|(_, k)| *k)
    }
    fn has_dynamic_closure(&self) -> bool {
        !self.1.is_empty()
    }
    fn will_build_phased_task_graph(&self, _: &RunTasksArgs, _: &Nodes) {}
    fn did_build_phased_task_graph(&self, _: &RunTasksArgs, _: &BTreeSet<String>) {}
}

fn render_deps(phases: &[TP], buckets: &dyn StaticAnalysisBuckets) -> BTreeMap<String, String> {
    let nodes: Vec<String> = ["a", "b", "c"].map(Into::into).into();
    let sel: BTreeSet<String> = nodes.iter().cloned().collect();
    let schedule = Schedule {
        deps: BTreeMap::from([
            ("a".into(), BTreeSet::new()),
            ("b".into(), BTreeSet::from(["a".into()])),
            ("c".into(), BTreeSet::from(["b".into()])),
        ]),
        sorted_nodes: nodes,
        all_selected_nodes: sel.clone(),
        selected_nodes: sel,
        ..Default::default()
    };
    let (g, _) = GraphBuilder::build_phased_task_graph(
        &schedule,
        &StubFactory,
        &Nodes::default(),
        Execute::Remote,
        phases,
        buckets,
        false,
        None,
        &InjectedRuns::default(),
    );
    print_task_graph(&g).into_iter().collect()
}

#[test]
fn compile_orders_render_after_ref_parents_when_sa_off() {
    let compile = &[TP::Render, TP::Analyze];
    let run = &[TP::Render, TP::Analyze, TP::Run];
    let on = StubBuckets::default();
    let mixed = StubBuckets(&["b", "c"], &[], HashMap::new());
    let dyn_off = StubBuckets(
        &["a", "b", "c"],
        &[
            ("b", IntrospectionKind::Execute),
            ("c", IntrospectionKind::This),
        ],
        HashMap::new(),
    );
    let cases: &[(&[TP], &dyn StaticAnalysisBuckets, &str, &str)] = &[
        (compile, &NoopStaticAnalysisBuckets, "a/render", "b/render"),
        (compile, &on, "a/analyze", "b/analyze"),
        (run, &NoopStaticAnalysisBuckets, "a/run", "b/run"),
        (compile, &mixed, "a/analyze", "b/render"),
        (compile, &dyn_off, "a/render", "b/render"),
    ];
    for &(phases, buckets, exp_b, exp_c) in cases {
        let deps = render_deps(phases, buckets);
        assert_eq!(deps["b/render"], exp_b);
        assert_eq!(deps["c/render"], exp_c);
    }
}
