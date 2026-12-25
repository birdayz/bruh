//! `--renderer`: which terminal frontend draws the interactive session.

/// The interactive terminal's frontend. The inline terminal is the default;
/// the full-screen ones are prototypes being compared.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Renderer {
    /// The inline terminal: native scrollback.
    #[default]
    Inline,
    /// Prototype A: full screen, ratatui + tachyonfx.
    FullscreenTachyonfx,
    /// Prototype B: full screen, iocraft.
    FullscreenIocraft,
}

impl Renderer {
    pub(crate) fn parse(value: &str) -> anyhow::Result<Self> {
        <Self as clap::ValueEnum>::from_str(value, false).map_err(|_| {
            anyhow::anyhow!(
                "unknown renderer `{value}`; choose inline, fullscreen-tachyonfx or fullscreen-iocraft"
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::Renderer;

    #[test]
    fn renderers_parse_by_their_flag_names() {
        assert_eq!(Renderer::parse("inline").unwrap(), Renderer::Inline);
        assert_eq!(
            Renderer::parse("fullscreen-tachyonfx").unwrap(),
            Renderer::FullscreenTachyonfx
        );
        assert_eq!(
            Renderer::parse("fullscreen-iocraft").unwrap(),
            Renderer::FullscreenIocraft
        );
        assert!(Renderer::parse("fullscreen").is_err());
        assert_eq!(Renderer::default(), Renderer::Inline);
    }
}
