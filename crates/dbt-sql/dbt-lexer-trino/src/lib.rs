pub mod generated {
    pub mod trino {
        #[allow(
            clippy::all,
            clippy::pedantic,
            clippy::nursery,
            clippy::restriction,
            warnings
        )]
        pub mod trinolexer {
            include!(concat!(env!("OUT_DIR"), "/trinolexer.rs"));
        }

        pub use trinolexer::TrinoLexer as Lexer;
    }
}

pub use generated::trino::*;
