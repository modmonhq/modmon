//! Which commit trees a host keeps, and when its disk counts as full.

use std::collections::BTreeSet;

use mm::domain::host_disk::{
    DiskFill, DiskSpace, disk_diagnostics, disk_warnings, trees_to_remove,
};

const GIB: u64 = 1024 * 1024 * 1024;

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

#[test]
fn the_newest_trees_and_the_needed_ones_stay() {
    let newest_first = names(&[
        "aaaaaaaaaaaa",
        "bbbbbbbbbbbb",
        "cccccccccccc",
        "dddddddddddd",
    ]);
    let needed = BTreeSet::from(["d".repeat(40)]);
    assert_eq!(
        trees_to_remove(&newest_first, &needed, 1),
        names(&["bbbbbbbbbbbb", "cccccccccccc"])
    );
    assert_eq!(
        trees_to_remove(&newest_first, &needed, 0),
        names(&["aaaaaaaaaaaa", "bbbbbbbbbbbb", "cccccccccccc"])
    );
    assert!(trees_to_remove(&newest_first, &BTreeSet::new(), 4).is_empty());
}

fn disk(total: u64, available: u64) -> DiskSpace {
    DiskSpace {
        paths: vec!["/".to_owned(), "/var/lib/mm".to_owned()],
        total_bytes: total,
        available_bytes: available,
    }
}

#[test]
fn a_disk_is_nearly_full_under_a_tenth_and_at_most_five_gib_free() {
    assert_eq!(disk(30 * GIB, 4 * GIB).fill(), DiskFill::Fine);
    assert_eq!(disk(30 * GIB, 2 * GIB).fill(), DiskFill::NearlyFull);
    assert_eq!(disk(2000 * GIB, 100 * GIB).fill(), DiskFill::Fine);
    assert_eq!(disk(2000 * GIB, 4 * GIB).fill(), DiskFill::NearlyFull);
    assert_eq!(disk(30 * GIB, 100 * 1024 * 1024).fill(), DiskFill::Full);
    assert_eq!(disk(30 * GIB, 0).fill(), DiskFill::Full);
}

#[test]
fn a_full_disk_is_an_error_and_a_nearly_full_one_a_warning() {
    let disks = [
        disk(30 * GIB, 2 * GIB),
        disk(30 * GIB, 0),
        disk(30 * GIB, 20 * GIB),
    ];
    let found = disk_diagnostics("app-1", &disks);
    let codes = found
        .iter()
        .map(|found| found.code.as_str())
        .collect::<Vec<_>>();
    assert_eq!(codes, ["MM_NODE_DISK_NEARLY_FULL", "MM_NODE_DISK_FULL"]);
    assert!(
        found[0]
            .message
            .contains("/ and /var/lib/mm: 2.0 GiB of 30.0 GiB free")
    );
    assert!(
        found[0]
            .help
            .as_deref()
            .is_some_and(|help| help.contains("keep-commits"))
    );
    assert_eq!(
        disk_warnings(&disks),
        [
            "disk nearly full, / and /var/lib/mm: 2.0 GiB of 30.0 GiB free",
            "disk full, / and /var/lib/mm: 0 MiB of 30.0 GiB free",
        ]
    );
}
