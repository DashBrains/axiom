//! `test-elf`: the workspace-built `hello` ELF, delivered in the boot
//! archive, is validated, mapped W^X, and run; it prints through `write` and
//! exits 42, and the kernel stays responsive.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use elf_check::Permissions;

use crate::arch::ring3::UserReturn;
use crate::console::println;
use crate::memory;
use crate::process::loader;
use crate::scheduler::clock;

pub(super) fn run() {
    let image = loader::boot_program("hello").expect("hello in the boot archive");
    let plan = elf_check::validate(image, &loader::policy()).expect("valid user-hello");
    let kernel_root = memory::kernel_root().expect("kernel root");
    let before = memory::stats().expect("memory stats");

    let mut executable = 0;
    for segment in plan.segments() {
        let (first, _) = segment.pages();
        assert!(
            memory::user_access(kernel_root, first).is_none(),
            "nothing mapped in the kernel's table"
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
            let access = context
                .user_access(page)
                .expect("segment page mapped for user");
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

    for segment in plan.segments() {
        assert!(
            memory::user_access(kernel_root, segment.pages().0).is_none(),
            "user pages must not appear in the kernel's own table"
        );
    }
    drop(context);

    let after = memory::stats().expect("memory stats");
    assert_eq!(after.user_pages, before.user_pages, "teardown unmaps");
    assert_eq!(after.frames_in_use, before.frames_in_use, "teardown frees");
    assert_eq!(after.address_spaces, before.address_spaces);

    assert_eq!(loader::run_boot_hello(), Ok(UserReturn::Exited(42)));
    assert_eq!(loader::run_boot_hello(), Ok(UserReturn::Exited(42)));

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
