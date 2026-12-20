pub mod generated {
    pub mod duckdb {
        #[allow(
            clippy::all,
            clippy::pedantic,
            clippy::nursery,
            clippy::restriction,
            warnings
        )]
        pub mod duckdblexer {
            include!(concat!(env!("OUT_DIR"), "/duckdblexer.rs"));
        }

        pub use duckdblexer::DuckdbLexer as Lexer;
    }
}

pub use generated::duckdb::*;
