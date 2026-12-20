//! Declarative description of the information schema.
//!
//! Each output table is described once, as a list of output columns paired with
//! the source column they are taken from. The output Arrow type is *derived*
//! from the source field rather than restated here, so a rename cannot change a
//! column's type by accident and there is no second copy of ~450 type
//! declarations to keep in step.
//!
//! Columns whose data has no source yet are declared with an explicit type and
//! emitted null-filled, so the shape a consumer sees is stable even before the
//! data exists.

use arrow_schema::DataType;

/// SQL namespace an output table belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ns {
    /// Project metadata. Snapshot semantics.
    Dbt,
    /// Runtime results. Replaced per invocation.
    DbtRt,
    /// Not part of the public contract; shape may change without notice.
    DbtInternal,
}

impl Ns {
    pub const fn prefix(self) -> &'static str {
        match self {
            Ns::Dbt => "dbt",
            Ns::DbtRt => "dbt_rt",
            Ns::DbtInternal => "dbt_internal",
        }
    }

    pub const ALL: &'static [Ns] = &[Ns::Dbt, Ns::DbtRt, Ns::DbtInternal];
}

/// Where an output table's rows come from.
#[derive(Debug, Clone, Copy)]
pub enum Src {
    /// Project a single source table.
    Table(&'static str),
    /// Left-join two source tables. Output columns resolve against `left`
    /// first, then `right`.
    Join {
        left: &'static str,
        right: &'static str,
        left_on: &'static str,
        right_on: &'static str,
    },
    /// Rows are assembled by dedicated code rather than by column projection.
    Own,
}

/// Row filter applied before projection.
#[derive(Debug, Clone, Copy)]
pub enum Filter {
    All,
    /// Keep rows whose `resource_type` is in the list.
    ResourceTypeIn(&'static [&'static str]),
}

/// Type of a column that has no source column to derive from.
#[derive(Debug, Clone, Copy)]
pub enum ColTy {
    Utf8,
    Bool,
    I64,
    ListUtf8,
    TsUtc,
}

impl ColTy {
    pub fn data_type(self) -> DataType {
        use arrow_schema::{Field, TimeUnit};
        use std::sync::Arc;
        match self {
            ColTy::Utf8 => DataType::Utf8,
            ColTy::Bool => DataType::Boolean,
            ColTy::I64 => DataType::Int64,
            ColTy::ListUtf8 => DataType::List(Arc::new(Field::new("item", DataType::Utf8, true))),
            ColTy::TsUtc => DataType::Timestamp(TimeUnit::Microsecond, Some(Arc::from("UTC"))),
        }
    }
}

/// A foreign key over several columns: each `(column, target column)` pair in
/// `on` joins a column of the declaring table to a column of `table`.
pub struct CompositeRef {
    /// Qualified name of the referenced table, such as `dbt.node_columns`.
    pub table: &'static str,
    pub on: &'static [(&'static str, &'static str)],
}

/// One output column.
pub struct ColSpec {
    /// Name in the information schema.
    pub out: &'static str,
    /// Name in the source table. Empty when `ty` is set.
    pub src: &'static str,
    /// Set only for columns with no source; such columns are null-filled.
    pub ty: Option<ColTy>,
    /// Part of the table's logical primary key. Documentation only: nothing
    /// enforces it, and the writer and views ignore it.
    pub pk: bool,
    /// Logical foreign keys, as `(table, column)` pairs with a qualified table
    /// name such as `dbt.dag_nodes`. A list so a column can name more than one
    /// target. Documentation only.
    pub refs: &'static [(&'static str, &'static str)],
    /// The references do not always resolve to a row, even when the target
    /// column is a whole key. Drawn as a dashed line. Documentation only.
    pub loose: bool,
    /// Logical foreign keys that span several columns of this table. Declared
    /// on one of the columns involved. Documentation only.
    pub composite: &'static [CompositeRef],
    /// The first element of the list column `src`, or null for an empty list.
    pub first: bool,
}

impl ColSpec {
    /// Marks the column as part of the table's logical primary key.
    pub const fn pk(mut self) -> Self {
        self.pk = true;
        self
    }

    /// Marks the references as not always resolving. A reference whose target
    /// column is not a whole key is dashed without this.
    pub const fn loose(mut self) -> Self {
        self.loose = true;
        self
    }

    /// Declares foreign keys over several columns, this one among them.
    pub const fn composite(mut self, composite: &'static [CompositeRef]) -> Self {
        self.composite = composite;
        self
    }

    /// Declares the logical foreign keys of the column.
    ///
    /// Takes a `'static` slice: a `const fn` cannot build one from its own
    /// arguments. Use a named `const` when several columns share a list.
    pub const fn refs(mut self, refs: &'static [(&'static str, &'static str)]) -> Self {
        self.refs = refs;
        self
    }
}

/// One output table.
pub struct TableSpec {
    pub ns: Ns,
    pub name: &'static str,
    pub src: Src,
    pub filter: Filter,
    pub cols: &'static [ColSpec],
}

impl TableSpec {
    /// `dbt.models` -> `dbt.models.parquet`
    pub fn file_name(&self) -> String {
        format!("{}.{}.parquet", self.ns.prefix(), self.name)
    }

    /// `dbt.models`
    pub fn qualified_name(&self) -> String {
        format!("{}.{}", self.ns.prefix(), self.name)
    }
}

/// Carried through unchanged.
pub const fn c(out: &'static str) -> ColSpec {
    ColSpec {
        out,
        src: out,
        ty: None,
        pk: false,
        refs: &[],
        loose: false,
        composite: &[],
        first: false,
    }
}

/// Renamed from `src`.
pub const fn r(out: &'static str, src: &'static str) -> ColSpec {
    ColSpec {
        out,
        src,
        ty: None,
        pk: false,
        refs: &[],
        loose: false,
        composite: &[],
        first: false,
    }
}

/// Declared with a type but no source; emitted null-filled.
pub const fn n(out: &'static str, ty: ColTy) -> ColSpec {
    ColSpec {
        out,
        src: "",
        ty: Some(ty),
        pk: false,
        refs: &[],
        loose: false,
        composite: &[],
        first: false,
    }
}

/// The first element of the list column `src`.
pub const fn first(out: &'static str, src: &'static str) -> ColSpec {
    ColSpec {
        out,
        src,
        ty: None,
        pk: false,
        refs: &[],
        loose: false,
        composite: &[],
        first: true,
    }
}
