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

/// Routing witness for the explicitly collected document opened by Files.
/// The receiving editor must revalidate this against the live store and
/// the exact bound file version; a token itself grants no authority.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegisteredNotesRoute {
    pub(crate) space: i64,
    pub(crate) root_revision: i64,
    pub(crate) document_id: String,
}

impl RegisteredNotesRoute {
    const PREFIX: &'static str = "jwm-notes-route-v1:";

    pub fn encode(&self) -> String {
        format!(
            "{}{}/{}:{}",
            Self::PREFIX,
            self.space,
            self.root_revision,
            self.document_id
        )
    }

    pub fn decode(token: &str) -> Option<Self> {
        if token.len() > 128 {
            return None;
        }
        let (scope, id) = token.strip_prefix(Self::PREFIX)?.split_once(':')?;
        let (space, revision) = scope.split_once('/')?;
        if !space.bytes().all(|b| b.is_ascii_digit())
            || !revision.bytes().all(|b| b.is_ascii_digit())
            || !crate::markdown::valid_id(id)
        {
            return None;
        }
        let space = space.parse().ok()?;
        let root_revision = revision.parse().ok()?;
        if space <= 0 || root_revision < 0 {
            return None;
        }
        Some(Self {
            space,
            root_revision,
            document_id: id.to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_route_token_is_bounded_and_strict() {
        let route = RegisteredNotesRoute {
            space: 12,
            root_revision: 7,
            document_id: "0123456789abcdef0123456789abcdef".into(),
        };
        let encoded = route.encode();
        assert_eq!(RegisteredNotesRoute::decode(&encoded), Some(route));
        for bad in [
            encoded.replace("12/7", "0/7"),
            encoded.replace("12/7", "12/-1"),
            encoded.replace("12/7", "99999999999999999999/7"),
            encoded.replace("route-v1", "route-v2"),
            format!("{encoded}0"),
            encoded.replace("abcdef", "ABCDEF"),
        ] {
            assert!(RegisteredNotesRoute::decode(&bad).is_none(), "{bad}");
        }
    }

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
