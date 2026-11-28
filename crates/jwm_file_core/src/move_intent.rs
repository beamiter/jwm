//! Local cross-mount move intent. A record is not proof that a move ran.
use crate::FileIdentity;

mod review;
mod storage;
pub use review::review_move_intent_contents;
use std::{
    ffi::{OsStr, OsString},
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
};
pub use storage::{
    MOVE_INTENT_SLOTS, MoveIntentSlot, inventory_move_intents, prepare_move_intent,
    read_move_intent,
};

const MAGIC: &[u8; 8] = b"JWMMOV01";
const PATH_LIMIT: usize = 4096;
const NAME_LIMIT: usize = 255;
const HEADER: usize = MAGIC.len() + 3 * 2 + 4 * 16;
pub const MOVE_INTENT_LIMIT: usize = HEADER + PATH_LIMIT + 2 * NAME_LIMIT;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MoveIntent {
    pub source_parent: FileIdentity,
    pub source_file: FileIdentity,
    pub source_name: OsString,
    pub destination_parent: FileIdentity,
    pub destination_file: FileIdentity,
    pub destination_path: PathBuf,
    pub destination_name: OsString,
}

fn take<const N: usize>(input: &mut &[u8]) -> Option<[u8; N]> {
    let (head, tail) = input.split_at_checked(N)?;
    *input = tail;
    head.try_into().ok()
}

fn identity(input: &mut &[u8]) -> Option<FileIdentity> {
    Some(FileIdentity {
        device: u64::from_le_bytes(take(input)?),
        inode: u64::from_le_bytes(take(input)?),
    })
}

impl MoveIntent {
    fn valid(&self) -> bool {
        fn name_ok(name: &OsStr) -> bool {
            name.len() <= NAME_LIMIT && crate::mkdir::single_name(name)
        }
        let path = self.destination_path.as_os_str();
        let destination_is_absolute = Path::new(path).is_absolute()
            && path.len() <= PATH_LIMIT
            && !path.as_bytes().contains(&0);
        destination_is_absolute
            && name_ok(&self.source_name)
            && name_ok(&self.destination_name)
            && self.source_parent != self.destination_parent
            && self.source_file != self.destination_file
            && self.source_parent.device == self.source_file.device
            && self.destination_parent.device == self.destination_file.device
    }

    pub fn encode(&self) -> Option<Vec<u8>> {
        if !self.valid() {
            return None;
        }
        let path = self.destination_path.as_os_str().as_bytes();
        let from = self.source_name.as_bytes();
        let to = self.destination_name.as_bytes();
        let mut output = Vec::with_capacity(HEADER + path.len() + from.len() + to.len());
        output.extend_from_slice(MAGIC);
        for bytes in [path, from, to] {
            output.extend_from_slice(&u16::try_from(bytes.len()).ok()?.to_le_bytes());
        }
        for id in [
            self.source_parent,
            self.source_file,
            self.destination_parent,
            self.destination_file,
        ] {
            output.extend_from_slice(&id.device.to_le_bytes());
            output.extend_from_slice(&id.inode.to_le_bytes());
        }
        for bytes in [path, from, to] {
            output.extend_from_slice(bytes);
        }
        Some(output)
    }

    pub fn decode(mut input: &[u8]) -> Option<Self> {
        if input.len() > MOVE_INTENT_LIMIT || &take::<8>(&mut input)? != MAGIC {
            return None;
        }
        let path_len = usize::from(u16::from_le_bytes(take(&mut input)?));
        let from_len = usize::from(u16::from_le_bytes(take(&mut input)?));
        let to_len = usize::from(u16::from_le_bytes(take(&mut input)?));
        if !(1..=PATH_LIMIT).contains(&path_len)
            || !(1..=NAME_LIMIT).contains(&from_len)
            || !(1..=NAME_LIMIT).contains(&to_len)
        {
            return None;
        }
        let source_parent = identity(&mut input)?;
        let source_file = identity(&mut input)?;
        let destination_parent = identity(&mut input)?;
        let destination_file = identity(&mut input)?;
        if input.len() != path_len + from_len + to_len {
            return None;
        }
        let (path, rest) = input.split_at(path_len);
        let (from, to) = rest.split_at(from_len);
        let result = Self {
            source_parent,
            source_file,
            source_name: OsString::from_vec(from.to_vec()),
            destination_parent,
            destination_file,
            destination_path: PathBuf::from(OsString::from_vec(path.to_vec())),
            destination_name: OsString::from_vec(to.to_vec()),
        };
        result.valid().then_some(result)
    }
}
