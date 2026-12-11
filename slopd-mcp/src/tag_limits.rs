/// Limits on caller tags supplied to agent creation and recovery tools.
#[derive(Clone, Copy, Debug)]
pub struct TagLimits {
    /// Maximum distinct caller tags across `tag` and `tags`; zero disables this limit.
    pub max_tags: usize,
    /// Maximum bytes per tag after trimming whitespace.
    pub max_tag_length: usize,
}

impl Default for TagLimits {
    fn default() -> Self {
        Self {
            max_tags: 16,
            max_tag_length: 64,
        }
    }
}

impl TagLimits {
    /// Maximum tag length supported by slopd's tmux set/unset commands.
    ///
    /// tmux's [16 KiB imsg budget](https://github.com/tmux/tmux/blob/3.7c/compat/imsg.h)
    /// includes a 16-byte header, 4-byte argc,
    /// and NUL-terminated arguments. The longer command is
    /// `set-option -t %4294967295 -p -u @slopd_tag_<tag>`: its arguments
    /// consume 44 bytes plus the tag, allowing every 32-bit pane ID.
    /// This is a transport bound, not a tmux option-name storage limit.
    pub const TMUX_MAX_TAG_LENGTH: usize = 16_384 - 16 - 4 - 44;

    pub(crate) fn validate(self) -> std::io::Result<()> {
        if !(1..=Self::TMUX_MAX_TAG_LENGTH).contains(&self.max_tag_length) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "max tag length must be 1..={} bytes to fit slopd's tmux set/unset commands",
                    Self::TMUX_MAX_TAG_LENGTH
                ),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::TagLimits;

    #[test]
    fn configured_lengths_must_fit_tmux_commands() {
        for length in [0, TagLimits::TMUX_MAX_TAG_LENGTH + 1, usize::MAX] {
            let limits = TagLimits {
                max_tags: 0,
                max_tag_length: length,
            };
            assert!(
                crate::SlopdMcp::new("unused.sock".into())
                    .with_tag_limits(limits)
                    .is_err()
            );
        }
        for length in [1, 64, TagLimits::TMUX_MAX_TAG_LENGTH] {
            let limits = TagLimits {
                max_tags: 0,
                max_tag_length: length,
            };
            assert!(
                crate::SlopdMcp::new("unused.sock".into())
                    .with_tag_limits(limits)
                    .is_ok()
            );
        }
    }
}
