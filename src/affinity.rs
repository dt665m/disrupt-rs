use core_affinity::CoreId;

pub(crate) fn checked_core(id: usize) -> CoreId {
    assert!(
        core_affinity::get_core_ids().is_some_and(|ids| ids.iter().any(|core| core.id == id)),
        "No core with ID={id} is available."
    );
    CoreId { id }
}

pub(crate) fn pin_current_thread(core: CoreId) {
    if !core_affinity::set_for_current(core) {
        eprintln!(
            "Could not pin processor thread '{}' to {core:?}.",
            std::thread::current().name().unwrap_or_default()
        );
    }
}
