pub mod generated {
    pub mod snowflake {
        #[allow(
            clippy::all,
            clippy::pedantic,
            clippy::nursery,
            clippy::restriction,
            warnings
        )]
        pub mod snowflakelexer {
            include!(concat!(env!("OUT_DIR"), "/snowflakelexer.rs"));
        }

        pub use snowflakelexer::SnowflakeLexer as Lexer;
    }
}

pub use generated::snowflake::*;
