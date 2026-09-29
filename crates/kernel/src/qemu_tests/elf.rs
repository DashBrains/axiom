//! `test-elf`: the workspace-built `user-hello` ELF, delivered as the boot
//! ramdisk, is validated, mapped W^X, and run; it prints through `write` and
//! exits 42, and the kernel stays responsive.

use elf_check::Permissions;

use crate::arch::ring3::UserReturn;
use crate::console::println;
use crate::{clock, loader, memory};

pub fn run() {
    let image = loader::ramdisk().expect("boot ramdisk");
    let plan = elf_check::validate(image, &loader::policy()).expect("valid user-hello");
    let mut executable = 0;
    for segment in plan.segments() {
        let (first, _) = segment.pages();
        assert!(
            memory::user_access(first).is_none(),
            "nothing mapped before load"
        );
        if segment.permissions == Permissions::ReadExecute {
            executable += 1;
        }
    }
    assert!(executable >= 1);

    // Load without running, to check the hardware-level permissions.
    let (context, entry) = loader::load(image).expect("load user-hello");
    assert_eq!(entry, plan.entry);
    for segment in plan.segments() {
        let (first, end) = segment.pages();
        let mut page = first;
        while page < end {
            let access = memory::user_access(page).expect("segment page mapped for user");
            let expected = match segment.permissions {
                Permissions::ReadExecute => (false, true),
                Permissions::Read => (false, false),
                Permissions::ReadWrite => (true, false),
            };
            assert_eq!(
                (access.writable, access.executable),
                expected,
                "page {page:#x}"
            );
            page += 4096;
        }
    }
    drop(context);
    for segment in plan.segments() {
        assert!(
            memory::user_access(segment.pages().0).is_none(),
            "teardown unmaps"
        );
    }

    assert_eq!(loader::run_ramdisk_program(), Ok(UserReturn::Exited(42)));
    assert_eq!(loader::run_ramdisk_program(), Ok(UserReturn::Exited(42)));
    let now = clock::ticks();
    while clock::ticks() == now {
        core::hint::spin_loop();
    }
    println!(
        "test elf: ok, {} byte image, {} segments mapped W^X, entry {:#x}, exited 42 twice, kernel responsive",
        image.len(),
        plan.segments().count(),
        plan.entry
    );
}
