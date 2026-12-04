# [The Once and Future dbt](https://en.wikipedia.org/wiki/The_Once_and_Future_King) (December 2026)

We did it! [We leveled up](https://www.youtube.com/watch?v=NyAtdyd7XOg&t=2s)! 

<img width="597" height="398" alt="grace and jerco collecting the gold star during community keynote" src="assets/level-up-summit.png" />

| **Version** | **When** | **Namesake** | **Stuff** |
| --- | --- | --- | --- |
| [v2.0](https://docs.getdbt.com/docs/dbt-versions/dbt-upgrade/upgrading-to-v2) | September | [Benjamin Franklin](https://github.com/dbt-labs/dbt/releases/tag/v2.0.0) | Faster Rust rewrite, at full parity with v1. Strict codified language spec. New parquet metadata artifacts, built for speed & scale, powering new dbt-docs and project quality checks. Two distributions: `dbt` is free to use with features powered by SQL comprehension (linting, static analysis). `dbt-oss`  includes only open source components. |
| v2.1 | December (beta) |  | `dbt eval`. Polish to info schema. Fixes to `--empty` (SQL comprehension). `schema_origin: local`. Improvements to performance and memory use. |

dbt v2.0 is generally available. [What once was, is once again](https://discourse.getdbt.com/t/release-dbt-core-v1-0-w-e-b-du-bois/3180#p-5506-renaming-3): It’s just `dbt`, and it can do a whole lot. That includes everything from dbt v1, plus:

- faster parser (written in Rust)
- more-performant, easier-to-install adapters, built on ADBC
- structured, hackable, agent-friendly, OTEL-compatible logs - for easier debugging and observability
- strict validation of the now-codified “dbt language”
- dbt Information Schema, a contracted metadata interface
- project quality `checks`, for assertions you want to make about your project metadata
- new-and-improved dbt-docs (powered by DuckDB WASM)
- model `freshness`, so you can quickly verify the freshness of marts you build or consume from upstream teams
- batched data tests - faster and cheaper, especially on query engines that bill for bytes scanned
- install agent skills (reusable instructions for your coding agents) via `dbt deps` ,

We publish two distributions of v2, both alike in dignity. `dbt` is the superset, with proprietary extensions for SQL comprehension; and `dbt-oss` is the subset, all the code with an Apache 2 license. When you install `dbt` (the superset), you also get:

- SQL comprehension (syntax, types, semantics) via `static_analysis` - `'baseline'` to start, `'strict'` when you’re ready - that also powers column-level lineage
- `dbt lint` - compatible with the most popular SQLFluff rules, plus dbt-specific ones (raw table references begone!), and built to be orders-of-magnitude faster in large projects
- local execution of unit tests, by translating warehouse dialect SQL into equivalent DuckDB
- a language server protocol (LSP), wrapping up all of the above in a modern developer experience, in the VSCode extension and fast iteration-feedback loops for agents

[Jerco's predictions circa 2022](https://github.com/dbt-labs/dbt/blob/main/docs/roadmap/2022-08-back-for-more.md) weren’t *exactly* correct, but by gosh, we did it:

<img width="683" height="265" alt="jerco's predictions about v2 from 2022 roadmap post" src="assets/2022-v2-predictions.png" />

### **Who’s using it?**

Last week, 1 out of every 4 dbt model ran on dbt v2. (Last month, it was 1 in 5; two months ago, it was 1 in 10.) We are thrilled to see the community coming with us, and we are excited to keep bashing bugs and supporting teams making the jump to v2 now that it’s generally available.

**The opportunity to rewrite is rare. We did this thing well enough the first time, that we got a chance to do it over again.**

Two lessons from our experience rebuilding dbt for major-version two:

- For [every](https://docs.getdbt.com/best-practices/dont-nest-your-curlies?version=2) [wonky](https://docs.getdbt.com/reference/dbt-jinja-functions/graph?version=2) [choice](https://docs.getdbt.com/reference/resource-configs/snapshots-jinja-legacy?version=2) [we](https://docs.getdbt.com/reference/global-configs/indirect-selection?version=2) [made](https://docs.getdbt.com/reference/configs-and-properties?version=2) in dbt’s first decade of existence, [we](https://docs.getdbt.com/community/resources/viewpoint?version=2) [got](https://docs.getdbt.com/docs/build/models?version=2) [a lot](https://docs.getdbt.com/docs/build/data-tests?version=2) [of things](https://docs.getdbt.com/docs/build/documentation?version=2) [right](https://docs.getdbt.com/best-practices/idempotence?version=2), whether by luck or genius or accident. Rewriting a beloved, widely-adopted piece of software is walking in a [green field](https://en.wikipedia.org/wiki/Greenfield_project) full of [fences](https://en.wiktionary.org/wiki/Chesterton%27s_fence) at knee level.
- Rewriting in a new language requires millions of lines of new code. (The full dbt v2 codebase, with all the extra tests and bells and whistles, clocks in at just over 6 million.) Thanks to coding agents, producing all that code is easier and faster than ever before. The still-very-hard part is making it work the same as a beloved existing framework that is very flexible and underspecified: several of those millions are tests covering every edge case.

### Vide etiam

If you want to know more about dbt v2, you’re in luck:

- [Joel’s dbt v2 GA blog post](https://docs.getdbt.com/blog/dbt-v2-is-ga) is as informative and punchy as ever
- [“Upgrading to v2” docs guide](https://docs.getdbt.com/docs/dbt-versions/dbt-upgrade/upgrading-to-v2) links out to pages on all the features listed above
- [Elias did a killer live demo](https://youtu.be/IU6vbdLfS34?si=Om828luxSvJlj3t9&t=2140) of v2 features building on top of another
- [Grace & Jeremy’s level-up adventure](https://www.youtube.com/watch?v=NyAtdyd7XOg) showed how dbt v2 fits into the open data ecosystem
- The [upcoming “dbt v2 for Practitioners” webinar](https://www.getdbt.com/resources/webinars/dbt-v2-for-practitioners) (Dec 9-10) will feature Anders, Vince, Grace
- The code powering the new foundation, all adapters, and all those features lives in a single repository - the once, and now once-again, [**dbt**](https://github.com/dbt-labs/dbt). Star it, subscribe to it; tell your friends, your friends-of-friends, your agents and your sub-agents.

## Next 6 months

Since the v2 GA announcement, our focus has been on stability, and we’ve already shipped >100 bug fixes in v2.0.X patch releases. We’re now shifting our energy toward preparing dbt v2.1, the first minor-version release in the v2.X series.

dbt v2.1 will include:

- polish to the dbt Information Schema, to lay the foundation for more types of metadata (think of all data available via static analysis!)
- fixes to  `--empty` and `--limit` flags, using real-deal SQL comprehension to conditionally handle subquery aliasing ([a thorny](https://github.com/dbt-labs/dbt/issues/9600), [longstanding](https://github.com/dbt-labs/dbt/issues/9600) [issue](https://github.com/dbt-labs/dbt-adapters/issues/124))
- a new `schema_origin` property so you can use source and function schemas defined in dbt to hydrate static analysis (original discussion [here](https://github.com/dbt-labs/dbt/discussions/15179))
- further improvements to performance and memory usage in large projects
- dbt Evals: a brand new experimental feature of the dbt framework to ensure data correctness in an age of agentic analytics

Some of these features may be available behind “experimental” flags in v2.1, depending on their maturity, as an opportunity to continue getting feedback before we lock in the spec.

## dbt Evals

*The name on everybody’s lips is gonna be Evals.*

Analytics engineers are no longer just building data products to power deterministic dashboards. These final models are increasingly fodder for agents to query in response to natural-language questions. This is tremendously powerful, as far as democratizing access to data, and also opens up tremendous opportunity for risk and regression: asking a slightly different question gets a very different answer; or today’s answer looks very different from yesterday’s.

To evaluate conversational analytics, as an integral part of the dbt workflow, dbt needs to know a lot of new things:

- how to interact directly with an agent / LLM, to process a natural-language data question
- how to classify a non-deterministic result as “pass” or “fail,” when it will be slightly different every time - including the option to use one LLM to judge the output of another

We think this looks like a new command (`dbt eval`) and a new set of constructs (`agents`, `evals`, `classifiers`, `llm_judge`). The full spec and proposal is in [dbt#17168](https://github.com/dbt-labs/dbt/discussions/17168).

If that’s interesting to you, if you have thoughts, if you’ve had experiences good & bad & ugly of putting agentic analytics into production on top of dbt models - we want to hear all about it. [Join us for a dbt Evals feedback session on December 2](https://luma.com/hpe92v6c).

## **What about dbt v1?**

In the next six months, we will release dbt v1.13. We’re not planning any new feature work in v1.13; you should expect bug fixes, code cleanup, and compatibility with Python 3.15.

This will be the last release in the dbt v1.X series, under long-term support. ”Long-term” means: at least three years, and until we see sufficient community adoption of dbt v2.X. During that support window, we’ll continue to release patches of v1.13.X.

dbt v2 is the future. If you’re blocked from upgrading today, reach out (`#dbt-v2` channel in the community slack). We’ve got bugs to bash and adapters to add. In the meantime, dbt v1 will continue to work, just as it does today.

## Further afield

These are currently out of scope for v2.1, but expect to hear more over the next several months as we scope and pick up this work — across the dbt v2 CLI, dbt platform, and your data warehouse(s):

- More adapters. We’re starting with more maturity for Spark, ClickHouse, and Fabric Warehouse. We’ll be tackling Postgres after, and improving the OSS contribution pathways to move the needle on long tail of adapters in the new year. (We have eyes on some Athena and Trino contributions already!)
- Integrating `Agents schema` into dbt - check out the [GitHub discussion](https://github.com/dbt-labs/dbt/discussions/15447), and watch the [recording from last month’s feedback session](https://www.youtube.com/watch?v=pLgjeCFrfDY)
- Compile-time and build-time `checks` ([dbt#16624](https://github.com/dbt-labs/dbt/issues/16624)), including checks that depends on column-level lineage and compiled logical plans
- Making it easier for agents to discover dbt packages, instead of rebuilding from scratch ([dbt#17046](https://github.com/dbt-labs/dbt/discussions/17046))
- Unit test your macros ([dbt#10547](https://github.com/dbt-labs/dbt/issues/10547))

If those are exciting to you - join us in GitHub discussions, at [our practitioner webinar](https://www.getdbt.com/resources/webinars/dbt-v2-for-practitioners), in the dbt community Slack. The `#dbt-v2` channel is especially active, and your direct line to the team building dbt every day.

## **Coda: a Zen of dbt**

*In honor of Tim Peters, who first authored [The Zen of Python](https://peps.python.org/pep-0020/) in 1999 and passed away earlier this year.*

The next decade of dbt is sure to be different from the last. But we believe that some things will last: building a product that is flexible yet opinionated, that deeply understands its domain and also makes its users feel seen. dbt-the-community is a force of chaotic good in the world of data (and sociotechnical) transformation; dbt-the-product has been our attempt to compile and codify the sum total of our collective experience and shared wisdom.

The list below is just a start. A lot of these are directly borrowed from or inspired by Perl, Python, and other giants on whose shoulders we have stood.

- We think and build in public. We are humble, curious, and eager to learn.
- Explicit is better than implicit.
- Make the easy things easy, and the hard things possible.
- dbt is a tool for getting your job done.
- One model file is one project resource is DAG node is one DWH object. This is the core abstraction and atomic building block of dbt (except for ephemeral models!)
- Less magical is better. A simple abstraction empowers users to be clever. A too-clever abstraction risks springing a leak. We love when complex things “just work” because of good abstractions added together.
- Defaults should be opinionated, and include escape hatches.
- User-space code is powerful. Use it responsibly.
- dbt sits between the “control plane” and the “data plane.” We think hard about which layer should own the complexity, and this debate is worthwhile.

May your models run swift and your lineage arrows true,

**JEG** (**J**erco **E**lias **G**race)