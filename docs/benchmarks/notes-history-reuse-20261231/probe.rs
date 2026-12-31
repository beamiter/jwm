use std::{io::Read, path::{Path,PathBuf}};
use jwm_content_core::FileVersion;
mod storage;mod history;mod search;
const MAX_TEXT_BYTES: u64 = 8 * 1024 * 1024;
const SIZE_ERROR: &str =
    "编码后的文件超过 8 MiB（含 BOM 和换行）。未写入文件，编辑内容仍保留，请缩短内容后重试。";

fn read_limited(reader: impl Read) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_TEXT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_TEXT_BYTES {
        return Err("文件实际内容超过 8 MiB，未打开或修改原文件。".into());
    }
    Ok(bytes)
}

#[derive(Debug)]
pub(crate) enum SaveError {
    Conflict,
    Other(String),
}

struct Notes;
impl Notes {
    fn import_old_backup_before(
        &self,
        store: &history::Store,
        primary: &str,
        legacy: &str,
        root: &Path,
        path: &Path,
        identity: (u64, u64),
    ) -> Result<(), SaveError> {
        if !store
            .list(primary, legacy)
            .map_err(SaveError::Other)?
            .is_empty()
        {
            return Ok(());
        }
        let mut backup = path.as_os_str().to_os_string();
        backup.push("~");
        let backup = PathBuf::from(backup);
        match std::fs::symlink_metadata(&backup) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(SaveError::Other(error.to_string())),
            Ok(_) => (),
        }
        let source = search::open_member(root, identity, &backup).map_err(SaveError::Other)?;
        let stamp = FileVersion::from(
            &source
                .metadata()
                .map_err(|error| SaveError::Other(error.to_string()))?,
        );
        let bytes = read_limited(&source).map_err(SaveError::Other)?;
        if FileVersion::from(
            &source
                .metadata()
                .map_err(|error| SaveError::Other(error.to_string()))?,
        ) != stamp
        {
            return Err(SaveError::Conflict);
        }
        store
            .capture(primary, legacy, &bytes, history::Reason::Legacy)
            .map_err(SaveError::Other)
    }
    fn import_old_backup(
        &self,
        store: &history::Store,
        primary: &str,
        legacy: &str,
        root: &Path,
        path: &Path,
        identity: (u64, u64),
    ) -> Result<Option<Vec<history::Version>>, SaveError> {
        // A nonempty result is already the validated, sorted snapshot list
        // for this locked Store. No legacy import takes place in that branch.
        let versions = store.list(primary, legacy).map_err(SaveError::Other)?;
        if !versions.is_empty() {
            return Ok(Some(versions));
        }
        let mut backup = path.as_os_str().to_os_string();
        backup.push("~");
        let backup = PathBuf::from(backup);
        match std::fs::symlink_metadata(&backup) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(SaveError::Other(error.to_string())),
            Ok(_) => (),
        }
        let source = search::open_member(root, identity, &backup).map_err(SaveError::Other)?;
        let stamp = FileVersion::from(
            &source
                .metadata()
                .map_err(|error| SaveError::Other(error.to_string()))?,
        );
        let bytes = read_limited(&source).map_err(SaveError::Other)?;
        if FileVersion::from(
            &source
                .metadata()
                .map_err(|error| SaveError::Other(error.to_string()))?,
        ) != stamp
        {
            return Err(SaveError::Conflict);
        }
        store
            .capture(primary, legacy, &bytes, history::Reason::Legacy)
            .map_err(SaveError::Other)?;
        Ok(None)
    }
fn before(&self,store:&history::Store,primary:&str,legacy:&str,root:&Path,path:&Path,identity:(u64,u64))->Result<Vec<history::Version>,SaveError> {
        self.import_old_backup_before(
            store,
            primary,
            legacy,
            root,
            path,
            identity,
        )?;
        let versions = store.list(primary, legacy).map_err(SaveError::Other)?;
Ok(versions)
}
fn after(&self,store:&history::Store,primary:&str,legacy:&str,root:&Path,path:&Path,identity:(u64,u64))->Result<Vec<history::Version>,SaveError> {
        let versions = match self.import_old_backup(
            store,
            primary,
            legacy,
            root,
            path,
            identity,
        )? {
            Some(versions) => versions,
            // The initially empty path may have imported a legacy backup.
            // Observe the store again in that case, as before.
            None => store.list(primary, legacy).map_err(SaveError::Other)?,
        };
Ok(versions)
}
}

#[cfg(test)]
mod probe {
    use super::*;
    use std::{fs::{self,OpenOptions},io::Write,os::unix::fs::OpenOptionsExt,path::PathBuf,time::{Instant,SystemTime,UNIX_EPOCH}};
    use sha2::{Sha256,Digest};
    struct Root(PathBuf);
    impl Root {
        fn new()->Self {
            let root=std::env::temp_dir().join(format!("notes-reuse-{}-{}",std::process::id(),SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
        fn store(&self)->history::Store {
            history::Store::open(&self.0,self.identity()).unwrap()
        }
        fn identity(&self)->(u64,u64) {
            FileVersion::from(&self.0.metadata().unwrap()).identity()
        }
        fn keys(&self)->(String,String) {history::keys(&self.0,&self.0.join("note.txt"),None).unwrap()}
    }
    impl Drop for Root {fn drop(&mut self){fs::remove_dir_all(&self.0).unwrap();}}
    #[test]
    fn actual_import_and_reuse_paths_keep_exact_versions_and_legacy() {
        for candidate in [false,true] {
            let root=Root::new();
            let path=root.0.join("note.txt");
            let backup=root.0.join("note.txt~");
            fs::write(&path,b"current").unwrap();
            let (key,legacy)=root.keys();
            let store=root.store();
            let notes=Notes;
            let read=||if candidate { notes.after(&store,&key,&legacy,&root.0,&path,root.identity()) }else {notes.before(&store,&key,&legacy,&root.0,&path,root.identity())};
            let count=history::scan_count();
            assert!(read().unwrap().is_empty());
            assert_eq!(history::scan_count()-count,2);
            fs::write(&backup,b"legacy bytes").unwrap();
            let entries=read().unwrap();
            assert_eq!(entries.len(),1);
            assert_eq!(store.read(&entries[0]).unwrap(),b"legacy bytes");
            fs::write(&backup,b"new backup ignored").unwrap();
            let count=history::scan_count();
            let next=read().unwrap();
            assert_eq!(history::scan_count()-count,if candidate{1}else{2});
            assert_eq!(format!("{entries:?}"),format!("{next:?}"));
            assert_eq!(fs::read(&backup).unwrap(),b"new backup ignored");
            assert_eq!(fs::read(&path).unwrap(),b"current");
            drop(store);
        }
    }
    #[test]
    fn actual_import_rejects_legacy_symlink_and_corrupt_history() {
        for candidate in [false,true] {
            let root=Root::new();
            let path=root.0.join("note.txt");
            let backup=root.0.join("note.txt~");
            fs::write(&path,b"source").unwrap();
            std::os::unix::fs::symlink(&path,&backup).unwrap();
            let (key,legacy)=root.keys();
            let store=root.store();
            let notes=Notes;
            let read=||if candidate { notes.after(&store,&key,&legacy,&root.0,&path,root.identity()) }else {notes.before(&store,&key,&legacy,&root.0,&path,root.identity())};
            assert!(read().is_err());
            fs::remove_file(&backup).unwrap();
            store.capture(&key,&legacy,b"snapshot",history::Reason::Save).unwrap();
            let group=root.0.join(".jwm-history").join(&key);
            let entry=fs::read_dir(group).unwrap().next().unwrap().unwrap().path();
            fs::remove_file(&entry).unwrap();
            std::os::unix::fs::symlink(&path,&entry).unwrap();
            assert!(read().is_err());
            assert_eq!(fs::read(&path).unwrap(),b"source");
            drop(store);
        }
    }
    #[test]
    #[ignore]
    fn paired_list_reuse() {
        for (groups,count) in [(128,16),(2048,1)] {
            let root=Root::new();
            let path=root.0.join("note.txt");
            fs::write(&path,b"current").unwrap();
            let store=root.store();
            let (key,legacy)=root.keys();
            let notes=Notes;
            for i in 0..groups {
                let name=if i==0{key.clone()}else{format!("d-{i:064x}")};
                let group=root.0.join(".jwm-history").join(name);
                fs::create_dir(&group).unwrap();
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&group,fs::Permissions::from_mode(0o700)).unwrap();
                for j in 0..count {
                    let bytes=format!("snapshot {i} {j}");
                    let nm=format!("{:020}-save-{:x}.v",i*count+j,Sha256::digest(bytes.as_bytes()));
                    OpenOptions::new().write(true).create_new(true).mode(0o600).open(group.join(nm)).unwrap().write_all(bytes.as_bytes()).unwrap();
                }
            }
            let before=||notes.before(&store,&key,&legacy,&root.0,&path,root.identity()).unwrap();
            let after=||notes.after(&store,&key,&legacy,&root.0,&path,root.identity()).unwrap();
            let expected=format!("{:?}",before());
            for mode in ["AB","AA"] {
                for i in 0..32 {
                    for ord in 0..2 {
                        let candidate=mode=="AB"&&(i+ord)%2==1;
                        let scans=history::scan_count();
                        let t=Instant::now();
                        let entries=if candidate{after()}else{before()};
                        let ns=t.elapsed().as_nanos();
                        assert_eq!(history::scan_count()-scans,if candidate{1}else{2});
                        assert_eq!(format!("{entries:?}"),expected);
                        println!("pair,{groups},{count},{mode},{i},{ord},{candidate},{ns}");
                    }
                }
            }
            drop(store);
        }
    }
}
