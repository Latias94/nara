macro_rules! physical_key_codes {
    ($(#[$doc:meta])* $($key:ident),+ $(,)?) => {
        $(#[$doc])*
        #[non_exhaustive]
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
        pub enum KeyCode {
            $($key,)+
        }

        impl KeyCode {
            /// Returns the stable wire name of this physical key.
            #[must_use]
            pub const fn wire_name(self) -> &'static str {
                match self {
                    $(Self::$key => stringify!($key),)+
                }
            }

            /// Resolves a case-sensitive physical key wire name.
            #[must_use]
            pub fn from_wire_name(name: &str) -> Option<Self> {
                match name {
                    $(stringify!($key) => Some(Self::$key),)+
                    _ => None,
                }
            }
        }
    };
}

physical_key_codes! {
    /// A physical keyboard position, using names from W3C `KeyboardEvent.code` and
    /// additional platform codes. The position is independent of the active layout.
    Escape,
    Space,
    Enter,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    IntlBackslash,
    IntlRo,
    IntlYen,
    AltLeft,
    AltRight,
    Backspace,
    CapsLock,
    ContextMenu,
    ControlLeft,
    ControlRight,
    MetaLeft,
    MetaRight,
    ShiftLeft,
    ShiftRight,
    Convert,
    KanaMode,
    Lang1,
    Lang2,
    Lang3,
    Lang4,
    Lang5,
    NonConvert,
    Delete,
    End,
    Help,
    Home,
    Insert,
    PageDown,
    PageUp,
    NumLock,
    Numpad0,
    Numpad1,
    Numpad2,
    Numpad3,
    Numpad4,
    Numpad5,
    Numpad6,
    Numpad7,
    Numpad8,
    Numpad9,
    NumpadAdd,
    NumpadBackspace,
    NumpadClear,
    NumpadClearEntry,
    NumpadComma,
    NumpadDecimal,
    NumpadDivide,
    NumpadEnter,
    NumpadEqual,
    NumpadHash,
    NumpadMemoryAdd,
    NumpadMemoryClear,
    NumpadMemoryRecall,
    NumpadMemoryStore,
    NumpadMemorySubtract,
    NumpadMultiply,
    NumpadParenLeft,
    NumpadParenRight,
    NumpadStar,
    NumpadSubtract,
    Fn,
    FnLock,
    PrintScreen,
    ScrollLock,
    Pause,
    BrowserBack,
    BrowserFavorites,
    BrowserForward,
    BrowserHome,
    BrowserRefresh,
    BrowserSearch,
    BrowserStop,
    Eject,
    LaunchApp1,
    LaunchApp2,
    LaunchMail,
    MediaPlayPause,
    MediaSelect,
    MediaStop,
    MediaTrackNext,
    MediaTrackPrevious,
    Power,
    Sleep,
    AudioVolumeDown,
    AudioVolumeMute,
    AudioVolumeUp,
    WakeUp,
    Meta,
    Hyper,
    Turbo,
    Abort,
    Resume,
    Suspend,
    Again,
    Copy,
    Cut,
    Find,
    Open,
    Paste,
    Props,
    Select,
    Undo,
    Hiragana,
    Katakana,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    F13,
    F14,
    F15,
    F16,
    F17,
    F18,
    F19,
    F20,
    F21,
    F22,
    F23,
    F24,
    F25,
    F26,
    F27,
    F28,
    F29,
    F30,
    F31,
    F32,
    F33,
    F34,
    F35,
    Backquote,
    Backslash,
    BracketLeft,
    BracketRight,
    Comma,
    Digit0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
    Equal,
    KeyA,
    KeyB,
    KeyC,
    KeyD,
    KeyE,
    KeyF,
    KeyG,
    KeyH,
    KeyI,
    KeyJ,
    KeyK,
    KeyL,
    KeyM,
    KeyN,
    KeyO,
    KeyP,
    KeyQ,
    KeyR,
    KeyS,
    KeyT,
    KeyU,
    KeyV,
    KeyW,
    KeyX,
    KeyY,
    KeyZ,
    Minus,
    Period,
    Quote,
    Semicolon,
    Slash,
    Tab,
}

#[cfg(test)]
mod tests {
    use super::KeyCode;

    #[test]
    fn physical_positions_use_their_wire_names() {
        for (key, name) in [
            (KeyCode::KeyW, "KeyW"),
            (KeyCode::Digit1, "Digit1"),
            (KeyCode::MetaRight, "MetaRight"),
            (KeyCode::NumpadMemorySubtract, "NumpadMemorySubtract"),
            (KeyCode::MediaTrackPrevious, "MediaTrackPrevious"),
        ] {
            assert_eq!(key.wire_name(), name);
            assert_eq!(KeyCode::from_wire_name(name), Some(key));
            #[cfg(feature = "serde")]
            {
                let encoded = serde_json::to_string(&key).unwrap();
                assert_eq!(encoded, format!("\"{name}\""));
                assert_eq!(serde_json::from_str::<KeyCode>(&encoded).unwrap(), key);
            }
        }
        assert_eq!(KeyCode::from_wire_name("w"), None);
        #[cfg(feature = "serde")]
        assert!(serde_json::from_str::<KeyCode>(r#"{"Character":"w"}"#).is_err());
    }
}
