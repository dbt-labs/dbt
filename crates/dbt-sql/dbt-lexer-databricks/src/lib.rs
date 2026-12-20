pub mod generated {
    pub mod databricks {
        #[allow(
            clippy::all,
            clippy::pedantic,
            clippy::nursery,
            clippy::restriction,
            warnings
        )]
        pub mod databrickslexer {
            include!(concat!(env!("OUT_DIR"), "/databrickslexer.rs"));
        }

        pub use databrickslexer::DatabricksLexer as Lexer;
    }
}

pub use generated::databricks::*;

pub(crate) mod lexer_support {
    use super::*;
    use databrickslexer::BaseLexerType;
    use dbt_antlr_runtime::char_stream::CharStream;
    use dbt_antlr_runtime::token_factory::TokenFactory;

    // Follows https://github.com/apache/spark/blob/26dbf651bf8c2389aeea950816288e1db666c611/sql/api/src/main/antlr4/org/apache/spark/sql/catalyst/parser/SqlBaseLexer.g4#L25-L45
    pub fn is_valid_decimal_boundary<'input, 'arena, Input, TF>(
        recog: &mut BaseLexerType<'input, 'arena, Input, TF>,
    ) -> bool
    where
        'input: 'arena,
        TF: TokenFactory<'input, 'arena> + 'arena,
        Input: CharStream<'input>,
    {
        let next = u32::try_from(recog.input.la(1))
            .ok()
            .and_then(char::from_u32);
        !next.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
    }
}
