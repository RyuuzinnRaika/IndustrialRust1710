//! IRW5-a: the opt-in generator identity (docs/72).
//!
//! Every IRW1-4 world has always generated with the IRW4 feature generator,
//! which is explicitly *not* Mojang's 1.7.10 terrain algorithm (the
//! [`crate::worldgen`] module note). The CLI `--generator` flag names which
//! generator owns a launch, so the jar-verified terrain chain (the unwired
//! [`crate::worldgen::genlayer`] biome graph and [`crate::worldgen::noise`]
//! foundation, docs/64 A01/A02) can later be selected deliberately instead
//! of silently replacing saved-world generation.
//!
//! In this build both foundations exist but nothing consumes them, so the
//! `vanilla` identity is parsed, validated and then refused fail-closed:
//! booting it here would relabel IRW4 terrain as vanilla terrain, which is
//! exactly the contract lie the envelope system refuses elsewhere.
use std::io::{self, ErrorKind};

/// Generator identities the `--generator` grammar accepts. Only
/// [`GeneratorId::Irw4`] can boot; [`GeneratorId::Vanilla`] is reserved for
/// the IRW5 terrain chain and refuses until that chain lands (docs/72).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GeneratorId {
    /// The shipped IRW4 deterministic feature generator (current behavior,
    /// the identity of every stored IRW1-4 world).
    Irw4,
    /// Reserved for the jar-verified 1.7.10 terrain chain: GenLayer biomes
    /// plus the bit-exact noise foundation, unwired in this build.
    Vanilla,
}

impl GeneratorId {
    /// Strict grammar: exact lowercase names, no aliases and no case
    /// folding. A misspelling must refuse, never silently fall back to the
    /// default identity.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "irw4" => Some(Self::Irw4),
            "vanilla" => Some(Self::Vanilla),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Irw4 => "irw4",
            Self::Vanilla => "vanilla",
        }
    }

    /// A launch proceeds only when this build can actually generate what the
    /// identity names. IRW4 is the whole current product; `vanilla` refuses
    /// rather than producing IRW4 terrain under a vanilla label.
    pub fn boot_allowed(self) -> io::Result<()> {
        match self {
            Self::Irw4 => Ok(()),
            Self::Vanilla => Err(io::Error::new(
                ErrorKind::Unsupported,
                format!(
                    "generator '{}' is reserved for the IRW5 terrain chain (docs/72): \
                     the jar-verified GenLayer and noise foundations are not wired into \
                     chunk generation in this build; refusing to relabel IRW4 terrain",
                    self.as_str()
                ),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generator_grammar_accepts_only_the_two_registered_names() {
        assert_eq!(GeneratorId::parse("irw4"), Some(GeneratorId::Irw4));
        assert_eq!(GeneratorId::parse("vanilla"), Some(GeneratorId::Vanilla));
        // No aliases, no case folding, no blank, no future names: a typo or
        // an unwired identity must refuse, not default to IRW4.
        for rejected in [
            "",
            " ",
            "irw4 ",
            " irw4",
            "IRW4",
            "Irw4",
            "vanilla ",
            "Vanilla",
            " VANILLA",
            "irw5",
            "irw1",
            "flat",
            "default",
            "DEFAULT",
            "minecraft",
            "largeBiomes",
        ] {
            assert_eq!(GeneratorId::parse(rejected), None, "{rejected:?}");
        }
        for id in [GeneratorId::Irw4, GeneratorId::Vanilla] {
            assert_eq!(GeneratorId::parse(id.as_str()), Some(id));
        }
    }

    #[test]
    fn vanilla_identity_boots_fail_closed_until_the_terrain_chain_lands() {
        GeneratorId::Irw4
            .boot_allowed()
            .expect("irw4 is the shipped generator");
        let error = GeneratorId::Vanilla
            .boot_allowed()
            .expect_err("vanilla must not boot while unwired");
        assert_eq!(error.kind(), ErrorKind::Unsupported);
        let message = error.to_string();
        assert!(
            message.contains("docs/72") && message.contains("relabel"),
            "{message}"
        );
    }
}
