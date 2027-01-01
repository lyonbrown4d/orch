use super::Operation;

pub(super) const STORAGE: &[Operation] = &[
    (
        "get",
        "/storage",
        "Admin",
        "Check storage peers and replica health",
        "",
        "StorageStatus",
    ),
    (
        "post",
        "/storage/reconcile",
        "Admin",
        "Check replicas, repair missing copies and collect expired blobs",
        "",
        "StorageStatus",
    ),
    (
        "get",
        "/storage/volumes",
        "Admin",
        "List snapshot volumes and retained versions",
        "",
        "[]VolumeHead",
    ),
    (
        "post",
        "/storage/volumes/{name}",
        "Admin",
        "Publish a new immutable snapshot if the current version matches",
        "VolumePush",
        "VolumeHead",
    ),
    (
        "get",
        "/storage/volumes/{name}",
        "Admin",
        "Read the latest or a retained volume snapshot",
        "",
        "VolumeSnapshot",
    ),
    (
        "delete",
        "/storage/volumes/{name}",
        "Admin",
        "Delete all versions if the current version matches and return the previous head",
        "",
        "VolumeHead",
    ),
];
