pub mod generated {
    pub mod bigquery {
        #[allow(
            clippy::all,
            clippy::pedantic,
            clippy::nursery,
            clippy::restriction,
            warnings
        )]
        pub mod bigquerylexer {
            include!(concat!(env!("OUT_DIR"), "/bigquerylexer.rs"));
        }

        pub use bigquerylexer::BigqueryLexer as Lexer;
    }
}

pub use generated::bigquery::*;
