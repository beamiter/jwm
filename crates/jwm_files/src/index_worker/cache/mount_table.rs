//! Mount topology that can change traversal under one selected search root.
use std::{io::Read, os::unix::ffi::OsStrExt, path::Path};

// inotify does not report mounting over an existing directory. Read mountinfo
// on the index thread, retaining ancestor mounts and every nested mount. Mounts
// elsewhere cannot affect descriptor-constrained traversal of this root.
pub(super) fn read(root: &Path) -> Option<Vec<u8>> {
    read_topology(root).map(|scope| scope.rows)
}

#[cfg(feature = "watched-name-search")]
pub(super) fn read_without_nested_mounts(root: &Path) -> Option<Vec<u8>> {
    read_topology(root)?.into_watched()
}

#[cfg(all(test, feature = "watched-name-search"))]
static RESOURCE_MOUNT_READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(all(test, feature = "watched-name-search"))]
pub(super) fn resource_mount_read_count() -> u64 {
    RESOURCE_MOUNT_READS.load(std::sync::atomic::Ordering::Relaxed)
}

fn read_topology(root: &Path) -> Option<Topology> {
    #[cfg(all(test, feature = "watched-name-search"))]
    RESOURCE_MOUNT_READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    const LIMIT: u64 = 4 * 1024 * 1024;
    let mut table = Vec::new();
    let read = std::fs::File::open("/proc/self/mountinfo")
        .ok()?
        .take(LIMIT + 1)
        .read_to_end(&mut table)
        .ok()?;
    if read == 0 || read as u64 > LIMIT {
        return None;
    }
    topology(&table, root)
}

fn decimal(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.iter().all(u8::is_ascii_digit)
}

fn absolute_path(bytes: &[u8]) -> bool {
    bytes.first() == Some(&b'/')
        && !bytes.contains(&0)
        && !bytes
            .split(|byte| *byte == b'/')
            .any(|part| matches!(part, b"." | b".."))
}

fn decode_path(encoded: &[u8]) -> Option<Vec<u8>> {
    let mut path = Vec::with_capacity(encoded.len());
    let mut offset = 0;
    while offset < encoded.len() {
        if encoded[offset] == b'\\' {
            let escape = encoded.get(offset + 1..offset + 4)?;
            path.push(match escape {
                b"040" => b' ',
                b"011" => b'\t',
                b"012" => b'\n',
                b"134" => b'\\',
                _ => return None,
            });
            offset += 4;
        } else {
            path.push(encoded[offset]);
            offset += 1;
        }
    }
    absolute_path(&path).then_some(path)
}

struct Topology {
    rows: Vec<u8>,
    // The normal full-index caller intentionally doesn't use this bit.
    #[cfg_attr(not(any(test, feature = "watched-name-search")), allow(dead_code))]
    nested: bool,
}

impl Topology {
    #[cfg(any(test, feature = "watched-name-search"))]
    fn into_watched(self) -> Option<Vec<u8>> {
        // Without metadata for every name, a pre-existing file mount cannot be
        // counted reliably. Publish no catalogue at all for a nested mount.
        (!self.nested).then_some(self.rows)
    }
}

#[cfg(test)]
fn relevant(table: &[u8], root: &Path) -> Option<Vec<u8>> {
    topology(table, root).map(|scope| scope.rows)
}

fn topology(table: &[u8], root: &Path) -> Option<Topology> {
    if !absolute_path(root.as_os_str().as_bytes()) {
        return None;
    }
    let mut rows = Vec::new();
    let mut enclosing_mount = false;
    let mut nested = false;
    for line in table.strip_suffix(b"\n")?.split(|byte| *byte == b'\n') {
        let fields: Vec<_> = line.split(|byte| *byte == b' ').collect();
        let separator = fields.iter().position(|field| *field == b"-")?;
        if separator < 6
            || fields.len() != separator + 4
            || fields.iter().any(|field| field.is_empty())
            || !decimal(fields[0])
            || !decimal(fields[1])
        {
            return None;
        }
        let mut device = fields[2].split(|byte| *byte == b':');
        if !decimal(device.next()?) || !decimal(device.next()?) || device.next().is_some() {
            return None;
        }
        // Validate the mounted subtree as well. Bind-mount roots and stacked
        // entries remain in the stored row so changing either invalidates it.
        decode_path(fields[3])?;
        let mountpoint = decode_path(fields[4])?;
        let mountpoint = Path::new(std::ffi::OsStr::from_bytes(&mountpoint));
        let ancestor = root.starts_with(mountpoint);
        enclosing_mount |= ancestor;
        let strict_descendant = !ancestor && mountpoint.starts_with(root);
        nested |= strict_descendant;
        if ancestor || strict_descendant {
            rows.push(line);
        }
    }
    if !enclosing_mount {
        return None;
    }
    // The kernel's row ordering does not change traversal. Retain duplicate
    // mountpoints and full records so stacked mount changes are observable.
    rows.sort_unstable();
    let mut snapshot = Vec::new();
    for line in rows {
        snapshot.extend_from_slice(line);
        snapshot.push(b'\n');
    }
    Some(Topology {
        rows: snapshot,
        nested,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &[u8] = b"20 1 8:1 / / rw - ext4 /dev/root rw\n";

    fn snapshot(extra: &[u8], root: &Path) -> Vec<u8> {
        relevant(&[ROOT, extra].concat(), root).unwrap()
    }

    #[test]
    fn watched_catalogue_declines_strict_nested_mounts_but_not_its_own_mount() {
        let root = Path::new("/home/me/project");
        let own = b"50 20 8:1 /source /home/me/project rw - ext4 /dev/root rw\n";
        let sibling = b"51 20 8:1 /other /home/me/project-old/name rw - ext4 /dev/root rw\n";
        let file_mount =
            b"52 50 8:1 /elsewhere/plain /home/me/project/nested.txt rw - ext4 /dev/root rw\n";
        let base = topology(&[ROOT, own].concat(), root)
            .unwrap()
            .into_watched()
            .unwrap();
        assert_eq!(
            topology(&[ROOT, own, sibling].concat(), root)
                .unwrap()
                .into_watched(),
            Some(base)
        );
        assert!(
            topology(&[ROOT, own, file_mount].concat(), root)
                .unwrap()
                .into_watched()
                .is_none()
        );
        assert!(relevant(&[ROOT, own, file_mount].concat(), root).is_some());
    }

    #[test]
    fn unrelated_mounts_and_same_prefix_siblings_do_not_change_the_snapshot() {
        let root = Path::new("/home/me/project");
        let baseline = snapshot(b"", root);
        let with_unrelated = snapshot(
            b"50 20 7:1 / /tmp/disposable rw - ext4 /dev/loop1 rw\n\
              51 20 0:51 / /home/me/projects rw - tmpfs tmpfs rw\n\
              52 20 0:52 / /home/me/project-old/nested rw - tmpfs tmpfs rw\n",
            root,
        );
        assert_eq!(baseline, with_unrelated);
    }

    #[test]
    fn ancestors_nested_bind_roots_and_stacked_mounts_are_observed() {
        let root = Path::new("/home/me/project");
        let nested = b"50 20 8:1 /source /home/me/project/vendor rw - ext4 /dev/root rw\n";
        let baseline = snapshot(b"", root);
        let observed = snapshot(nested, root);
        assert_ne!(baseline, observed);
        for changed in [
            b"50 20 8:1 /changed /home/me/project/vendor rw - ext4 /dev/root rw\n".as_slice(),
            b"50 20 8:1 /source /home/me/project/vendor rw - ext4 /dev/root rw\n\
              51 50 8:1 /other /home/me/project/vendor rw - ext4 /dev/root rw\n"
                .as_slice(),
            b"50 20 8:1 /source /home/me/project rw - ext4 /dev/root rw\n".as_slice(),
        ] {
            assert_ne!(observed, snapshot(changed, root));
        }
        assert_ne!(
            baseline,
            snapshot(b"49 20 8:2 / /home rw - ext4 /dev/other rw\n", root)
        );
    }

    #[test]
    fn decoded_paths_use_native_bytes_and_component_boundaries() {
        let root = Path::new(std::ffi::OsStr::from_bytes(b"/selected space\t\n\\\xff"));
        let selected =
            b"50 20 0:50 / /selected\\040space\\011\\012\\134\xff/nested rw - tmpfs tmpfs rw\n";
        assert_ne!(snapshot(b"", root), snapshot(selected, root));
        let sibling =
            b"50 20 0:50 / /selected\\040space\\011\\012\\134\xff-other rw - tmpfs tmpfs rw\n";
        assert_eq!(snapshot(b"", root), snapshot(sibling, root));
    }

    #[test]
    fn malformed_or_incomplete_observations_cannot_become_a_trusted_snapshot() {
        for bytes in [
            b"".as_slice(),
            b"20 1 8:1 / / rw - ext4 /dev/root\n".as_slice(),
            b"20 1 8:1 / /bad\\000path rw - ext4 /dev/root rw\n".as_slice(),
            b"20 1 8:1 / /bad\\04 rw - ext4 /dev/root rw\n".as_slice(),
            b"20 1 8:1 / /home/../other rw - ext4 /dev/root rw\n".as_slice(),
            b"20 1 broken / / rw - ext4 /dev/root rw\n".as_slice(),
            b"20 1 8:1 / /other rw - ext4 /dev/root rw\n".as_slice(),
        ] {
            assert!(relevant(bytes, Path::new("/home/me")).is_none());
        }
    }

    #[test]
    fn mount_record_order_does_not_change_the_observation() {
        let a = b"50 20 0:50 / /home/me/a rw - tmpfs tmpfs rw\n";
        let b = b"51 20 0:51 / /home/me/b rw - tmpfs tmpfs rw\n";
        assert_eq!(
            snapshot(
                &[a.as_slice(), b.as_slice()].concat(),
                Path::new("/home/me")
            ),
            snapshot(
                &[b.as_slice(), a.as_slice()].concat(),
                Path::new("/home/me")
            )
        );
    }
}
