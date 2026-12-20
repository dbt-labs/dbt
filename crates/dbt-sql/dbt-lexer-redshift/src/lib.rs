pub mod generated {
    pub mod redshift {
        #[allow(
            clippy::all,
            clippy::pedantic,
            clippy::nursery,
            clippy::restriction,
            warnings
        )]
        pub mod redshiftlexer {
            include!(concat!(env!("OUT_DIR"), "/redshiftlexer.rs"));
        }

        pub use redshiftlexer::RedshiftLexer as Lexer;
    }
}

pub use generated::redshift::*;
