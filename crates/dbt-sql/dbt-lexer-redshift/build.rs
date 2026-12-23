fn main() {
    dbt_antlr_codegen::Config::new("src/RedshiftLexer.g4")
        .generate()
        .unwrap_or_else(|error| panic!("{error}"));
}
