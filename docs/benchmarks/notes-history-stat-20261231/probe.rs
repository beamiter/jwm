// Private benchmark: insert this method inside impl Store, and the module at the end of notes_history.rs.
#[cfg(test)]
    fn all_before(&self) -> Result<Vec<Version>, String> {
        let mut versions = Vec::new();
        for entry in fs::read_dir(anchored(&self.history, ".")).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let Some(group) = entry
                .file_name()
                .to_str()
                .filter(|name| valid_group(name))
                .map(str::to_owned)
            else {
                continue;
            };
            let opened = self.group(&group, false)?;
            for file in fs::read_dir(anchored(&opened, ".")).map_err(|e| e.to_string())? {
                let file = file.map_err(|e| e.to_string())?;
                let metadata = fs::symlink_metadata(file.path()).map_err(|e| e.to_string())?;
                let Some(name) = file.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if let Some(version) = parse(&group, &name, &metadata) {
                    private(&metadata, false)?;
                    if metadata.len() > MAX_TEXT_BYTES {
                        return Err("历史快照超过 8 MiB，已保留并停止改写。".into());
                    }
                    versions.push(version);
                }
            }
        }
        versions.sort_by(|a, b| {
            a.timestamp
                .cmp(&b.timestamp)
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(versions)
    }

#[cfg(test)]
mod metadata_probe {
    use super::*;
    use std::{os::unix::fs::PermissionsExt, time::Instant};
    fn signature(versions: Vec<Version>) -> Vec<(String,String,u64,u64,FileVersion,bool)> {
        versions.into_iter().map(|v|(v.group,v.name,v.timestamp,v.bytes,v.stamp,v.pending)).collect()
    }
    #[test]
    fn descriptor_metadata_matches_history_with_links_and_replacement() {
        let root=std::env::temp_dir().join(format!("history-meta-check-{}",std::process::id()));
        fs::create_dir(&root).unwrap();
        let store=Store::open(&root,FileVersion::from(&root.metadata().unwrap()).identity()).unwrap();
        let key=format!("d-{:064x}",1);
        let group=store.group(&key,true).unwrap();
        let path=anchored(&group,&format!("{:020}-save-{}.v",1,"a".repeat(64)));
        let file=OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path).unwrap();
        file.set_len(12).unwrap();
        assert_eq!(signature(store.all_before().unwrap()),signature(store.all().unwrap()));
        let outside=root.join("outside");
        fs::write(&outside,b"protected").unwrap();
        fs::set_permissions(&outside,fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&outside,&path).unwrap();
        assert_eq!(store.all_before().unwrap_err(),store.all().unwrap_err());
        fs::remove_file(&path).unwrap();
        fs::hard_link(&outside,&path).unwrap();
        assert_eq!(store.all_before().unwrap_err(),store.all().unwrap_err());
        fs::remove_file(&path).unwrap();
        assert_eq!(fs::read(&outside).unwrap(),b"protected");
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    #[ignore]
    fn paired_history_scan() {
        let root=std::env::temp_dir().join(format!("history-meta-bench-{}",std::process::id()));
        for (groups,count) in [(128,16),(2048,1)] {
            fs::create_dir(&root).unwrap();
            let store=Store::open(&root,FileVersion::from(&root.metadata().unwrap()).identity()).unwrap();
            for i in 0..groups {
                let key=format!("d-{i:064x}");
                let group=store.group(&key,true).unwrap();
                for j in 0..count {
                    let name=format!("{j:020}-save-{:064x}.v",j);
                    OpenOptions::new().write(true).create_new(true).mode(0o600).open(anchored(&group,&name)).unwrap().set_len(j+1).unwrap();
                }
            }
            let expected=signature(store.all_before().unwrap());
            assert_eq!(expected.len(),2048);
            for mode in ["AB","AA"] {
                for i in 0..32 {
                    for ord in 0..2usize {
                        let new=mode=="AB" && (i+ord)%2==1;
                        let t=Instant::now();
                        let v=if new { store.all().unwrap() } else {store.all_before().unwrap()};
                        let ns=t.elapsed().as_nanos();
                        assert_eq!(signature(v),expected);
                        println!("pair,{groups},{count},{mode},{i},{ord},{new},{ns}");
                    }
                }
            }
            drop(store);fs::remove_dir_all(&root).unwrap();
        }
    }
}
