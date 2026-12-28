//! Compiled stock shaders owned by this renderer.

pub(crate) mod builtin {
    mod stock {
        include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
    }
    pub(crate) mod culling {
        include!(concat!(env!("OUT_DIR"), "/culling/builtins.rs"));
    }
    pub(crate) use stock::*;

    #[cfg(test)]
    pub fn all_builtins() -> Vec<(&'static str, &'static str)> {
        let mut sources = stock::all_builtins();
        sources.extend(culling::all_builtins());
        sources
    }
}

#[cfg(test)]
#[path = "../tests/unit/shader.rs"]
mod tests;
