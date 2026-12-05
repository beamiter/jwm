//! The filesystem witness passed from Files to an explicit Notes launch.

use std::fmt::Write as _;

const PREFIX: &str = "jwm-notes-member-v1:";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NotesMemberVersion {
    pub root: (u64, u64),
    pub file: [u8; 56],
}

impl NotesMemberVersion {
    pub fn encode(self) -> String {
        let (device, inode) = self.root;
        let mut token = format!("{PREFIX}{device:016x}{inode:016x}:");
        for byte in self.file {
            let _ = write!(token, "{byte:02x}");
        }
        token
    }

    pub fn decode(token: &str) -> Option<Self> {
        let (root, stamp) = token.strip_prefix(PREFIX)?.split_once(':')?;
        if root.len() != 32
            || stamp.len() != 112
            || !root
                .bytes()
                .chain(stamp.bytes())
                .all(|byte| byte.is_ascii_hexdigit())
        {
            return None;
        }
        let device = u64::from_str_radix(&root[..16], 16).ok()?;
        let inode = u64::from_str_radix(&root[16..], 16).ok()?;
        let mut file = [0; 56];
        for (index, byte) in file.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&stamp[index * 2..index * 2 + 2], 16).ok()?;
        }
        Some(Self {
            root: (device, inode),
            file,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_member_token_binds_root_and_full_version() {
        let version = NotesMemberVersion {
            root: (3, u64::MAX),
            file: std::array::from_fn(|index| index as u8),
        };
        let token = version.encode();
        assert_eq!(NotesMemberVersion::decode(&token), Some(version));
        assert_eq!(NotesMemberVersion::decode(&format!("{token}00")), None);
        assert_eq!(
            NotesMemberVersion::decode(&token.replace("0000", "你好")),
            None
        );
        assert_eq!(
            NotesMemberVersion::decode(&token.replace("member-v1", "member-v2")),
            None
        );
    }
}
