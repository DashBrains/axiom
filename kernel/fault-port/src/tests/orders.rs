//! The orders that ADR 0050 names, one at a time.

use super::*;

/// A native process with a port of its own and one of its thread.
struct Two {
    kernel: Kernel,
    process: ProcessId,
    thread: ThreadId,
    inner: PortId,
    outer: PortId,
}

fn two_levels() -> Two {
    let mut kernel = Kernel::new();
    let (inner, outer) = (kernel.port(), kernel.port());
    let process = kernel.native();
    let thread = kernel.running(process);
    kernel.thread_ports.insert(thread, inner);
    kernel.process_ports.insert(process, outer);

    Two {
        kernel,
        process,
        thread,
        inner,
        outer,
    }
}

#[test]
fn a_port_bound_before_the_reaper_comes_gets_only_new_faults() {
    for delivered in [false, true] {
        let Two {
            mut kernel,
            thread,
            inner,
            outer,
            ..
        } = two_levels();
        assert_eq!(kernel.stop(thread), first_at(inner));
        let ticket = if delivered {
            kernel.deliver(inner, thread)
        } else {
            0
        };

        kernel.close(inner);
        let new = kernel.port();
        kernel.thread_ports.insert(thread, new);

        assert_eq!(
            kernel.answer((inner, ticket), Action::Resume),
            Answered::NotFound
        );
        assert_eq!(
            kernel.reap(inner),
            (vec![], vec![(thread, first_at(outer))])
        );
        assert!(!kernel.is_readable(new));

        // The next fault begins at the new port.
        let ticket = kernel.deliver(outer, thread);
        assert_eq!(
            kernel.answer((outer, ticket), Action::Resume),
            Answered::Runs
        );
        assert_eq!(kernel.stop(thread), first_at(new));
    }
}

#[test]
fn a_port_bound_to_a_process_before_the_reaper_comes_saves_nobody() {
    let mut kernel = Kernel::new();
    let old = kernel.port();
    let process = kernel.native();
    let threads = [kernel.running(process), kernel.running(process)];
    kernel.process_ports.insert(process, old);
    kernel.stop(threads[0]);

    kernel.close(old);
    let new = kernel.port();
    kernel.process_ports.insert(process, new);
    assert_eq!(kernel.stop(threads[1]), first_at(new));

    // Both ports are at one level. The reaper goes by where the thread stands.
    let (ended, moves) = kernel.reap(old);
    assert_eq!(ended, []);
    assert_eq!(moves, [(threads[0], Stopped::End(EndReason::Faulted))]);
    assert_eq!(kernel.line(new), [], "the other thread ended with it");
    assert!(!kernel.is_readable(new));
}

#[test]
fn a_binding_that_ends_takes_a_thread_from_a_closed_port_of_its_level() {
    let Two {
        mut kernel,
        process,
        thread,
        inner,
        outer,
    } = two_levels();
    kernel.stop(thread);
    kernel.close(inner);
    let new = kernel.port();
    kernel.thread_ports.insert(thread, new);

    assert_eq!(kernel.unbind_thread(thread), [(thread, first_at(outer))]);
    assert_eq!(kernel.reap(inner), (vec![], vec![]));

    // The same for the level of the process, where nothing is left outward.
    kernel.close(outer);
    let new = kernel.port();
    kernel.process_ports.insert(process, new);
    assert_eq!(
        kernel.unbind_process(process),
        [(thread, Stopped::End(EndReason::Faulted))]
    );
    assert_eq!(kernel.reap(outer), (vec![], vec![]));
}

#[test]
fn two_ports_of_one_level_keep_their_own_order() {
    let mut kernel = Kernel::new();
    let (old, new, around) = (kernel.port(), kernel.port(), kernel.port());
    kernel.outer = Some(around);
    let process = kernel.native();
    let threads: Vec<_> = (0..5).map(|_| kernel.running(process)).collect();
    kernel.process_ports.insert(process, old);
    kernel.stop(threads[3]);
    kernel.stop(threads[0]);
    kernel.close(old);
    kernel.process_ports.insert(process, new);
    kernel.stop(threads[4]);
    kernel.stop(threads[1]);

    let moves = kernel.unbind_process(process);

    assert_eq!(moves.len(), 4);
    assert_eq!(
        (moves[0].1, moves[1].1),
        (first_at(around), behind_at(around))
    );
    let line = kernel.line(around);
    let place = |thread| line.iter().position(|&other| other == thread).unwrap();
    assert!(place(threads[3]) < place(threads[0]), "of the old port");
    assert!(place(threads[4]) < place(threads[1]), "of the new port");
    assert_eq!((kernel.line(old), kernel.line(new)), (vec![], vec![]));
}

#[test]
fn moved_threads_stand_behind_those_that_were_there() {
    let Two {
        mut kernel,
        process,
        thread: a,
        inner,
        outer,
    } = two_levels();
    let (b, c) = (kernel.running(process), kernel.running(process));
    kernel.thread_ports.insert(b, inner);
    kernel.stop(a);
    assert_eq!(kernel.stop(c), first_at(outer));
    assert_eq!(kernel.stop(b), behind_at(inner));

    // The time of the stop does not count, only when a thread comes.
    let (ticket_a, ticket_b) = (kernel.deliver(inner, a), kernel.deliver(inner, b));
    assert_eq!(
        kernel.answer((inner, ticket_b), Action::PassOn),
        Answered::Moved(behind_at(outer))
    );
    assert_eq!(
        kernel.answer((inner, ticket_a), Action::PassOn),
        Answered::Moved(behind_at(outer))
    );

    assert_eq!(kernel.line(outer), [c, b, a]);
    for thread in [c, b, a] {
        kernel.deliver(outer, thread);
    }
    assert_eq!(kernel.receive(outer), Delivery::Empty);
}

#[test]
fn threads_of_a_closed_port_move_in_its_order() {
    let mut kernel = Kernel::new();
    let (inner, around) = (kernel.port(), kernel.port());
    kernel.outer = Some(around);
    let processes = [kernel.native(), kernel.native()];
    let mut threads = Vec::new();
    for index in 0..6 {
        let process = processes[index % 2];
        kernel.process_ports.insert(process, inner);
        let thread = kernel.running(process);
        kernel.stop(thread);
        threads.push(thread);
    }
    let first = kernel.deliver(inner, threads[0]);
    kernel.deliver(inner, threads[1]);
    kernel.close(inner);

    // One process in each step, and those of one process in their order.
    let (step, moves) = kernel.reap_step(inner);
    assert_eq!(step, Step::Move(processes[0]));
    assert_eq!(moves.len(), 3);
    let (step, _) = kernel.reap_step(inner);
    assert_eq!(step, Step::Move(processes[1]));
    assert_eq!(kernel.reap_step(inner), (Step::Done, vec![]));

    let expected = [0, 2, 4, 1, 3, 5].map(|index| threads[index]);
    assert_eq!(kernel.line(around), expected);
    assert_eq!(look(&kernel.world, around, first), Look::Void);
}

#[test]
fn a_process_that_ends_leaves_every_port() {
    let mut kernel = Kernel::new();
    let port = kernel.port();
    let (ending, staying) = (kernel.native(), kernel.native());
    kernel.process_ports.insert(ending, port);
    kernel.process_ports.insert(staying, port);
    let delivered = kernel.running(ending);
    let waiting = kernel.running(ending);
    let other = kernel.running(staying);
    for thread in [delivered, waiting, other] {
        kernel.stop(thread);
    }
    let ticket = kernel.deliver(port, delivered);

    kernel.end(ending);

    assert_eq!(kernel.line(port), [other]);
    assert_eq!(kernel.standing(ending), []);
    assert_eq!(
        kernel.answer((port, ticket), Action::Resume),
        Answered::NotFound
    );
    kernel.deliver(port, other);
    assert_eq!(kernel.receive(port), Delivery::Empty);

    // The last report that waits goes with its process.
    let last = kernel.running(staying);
    kernel.stop(last);
    assert!(kernel.is_readable(port));
    kernel.end(staying);
    assert!(!kernel.is_readable(port));
    assert_eq!(kernel.line(port), []);
}

#[test]
fn a_foreign_process_without_a_started_thread_ends_with_its_port() {
    let mut kernel = Kernel::new();
    let port = kernel.port();
    let empty = kernel.foreign(port);
    let created = kernel.foreign(port);
    let thread = kernel.created(created);
    let gone = kernel.foreign(port);
    kernel.end(gone);
    assert_eq!(kernel.foreign_at(port), [empty, created]);

    kernel.close(port);

    // A start just after the close is still right.
    kernel.start(thread);
    assert_eq!(kernel.reap(port), (vec![empty, created], vec![]));
    assert!(kernel.has_ended(thread));
}

#[test]
fn a_foreign_thread_that_stops_after_the_close_ends_its_process_once() {
    let mut kernel = Kernel::new();
    let port = kernel.port();
    let process = kernel.foreign(port);
    let thread = kernel.running(process);
    let waiting = kernel.running(process);
    kernel.stop(waiting);
    kernel.close(port);

    assert_eq!(kernel.stop(thread), Stopped::End(EndReason::PortClosed));

    assert!(kernel.has_ended(waiting));
    assert_eq!(kernel.reap(port), (vec![], vec![]), "nothing is left");
}

struct Served {
    kernel: Kernel,
    port: PortId,
    thread: ThreadId,
}

fn served() -> Served {
    let mut kernel = Kernel::new();
    let port = kernel.port();
    let process = kernel.foreign(port);
    let thread = kernel.running(process);

    Served {
        kernel,
        port,
        thread,
    }
}

/// A wait at `port` that made it readable and satisfies a request.
fn marked_at(port: PortId) -> Stopped {
    Stopped::Wait {
        port,
        became_readable: true,
        satisfies_request: true,
    }
}

#[test]
fn a_request_before_a_report_is_satisfied_by_it() {
    let Served {
        mut kernel,
        port,
        thread,
    } = served();
    let running = Request::Asked {
        stands_at_port: false,
    };
    assert_eq!(kernel.request(port, thread), running);
    assert_eq!(kernel.request(port, thread), running, "a second caller");

    assert_eq!(kernel.stop(thread), marked_at(port));

    // One report satisfies both, and no other has the mark.
    let ticket = kernel.deliver(port, thread);
    kernel.answer((port, ticket), Action::Resume);
    assert_eq!(kernel.stop(thread), first_at(port));
}

#[test]
fn a_request_during_a_report_needs_a_new_one() {
    for delivered_first in [false, true] {
        let Served {
            mut kernel,
            port,
            thread,
        } = served();
        assert_eq!(kernel.stop(thread), first_at(port));
        let standing = Request::Asked {
            stands_at_port: true,
        };

        let ticket = if delivered_first {
            let ticket = kernel.deliver(port, thread);
            assert_eq!(kernel.request(port, thread), standing);
            ticket
        } else {
            assert_eq!(kernel.request(port, thread), standing);
            assert_eq!(kernel.request(port, thread), standing, "a second caller");
            kernel.deliver(port, thread)
        };

        // The old ticket stays good, and the request survives the answer.
        assert_eq!(
            kernel.answer((port, ticket), Action::Resume),
            Answered::Runs
        );
        assert_eq!(kernel.stop(thread), marked_at(port));
        let ticket = kernel.deliver(port, thread);
        kernel.answer((port, ticket), Action::Resume);
        assert_eq!(kernel.stop(thread), first_at(port));
    }
}

#[test]
fn a_request_after_a_marked_report_is_another_one() {
    let Served {
        mut kernel,
        port,
        thread,
    } = served();
    kernel.request(port, thread);
    assert_eq!(kernel.stop(thread), marked_at(port));
    let ticket = kernel.deliver(port, thread);
    kernel.request(port, thread);

    kernel.answer((port, ticket), Action::Resume);

    assert_eq!(kernel.stop(thread), marked_at(port));
}

#[test]
fn a_request_names_only_live_foreign_threads_of_its_port() {
    let Served {
        mut kernel,
        port,
        thread,
    } = served();
    let other = kernel.port();
    let native = kernel.native();
    kernel.process_ports.insert(native, port);
    let native = kernel.running(native);
    let process = kernel.world.threads[&thread].process();
    let created = kernel.created(process);

    assert_eq!(kernel.request(other, thread), Request::Void);
    assert_eq!(kernel.request(port, native), Request::Void);
    assert_eq!(kernel.request(port, created), Request::Void);
    kernel.start(created);
    assert_eq!(
        kernel.stop(created),
        first_at(port),
        "a refused request leaves no mark"
    );

    kernel.close(port);
    assert_eq!(kernel.request(port, thread), Request::Void);
}

#[test]
fn a_ticket_works_once_and_only_at_its_port() {
    let Served {
        mut kernel,
        port,
        thread,
    } = served();
    let other = kernel.port();
    kernel.stop(thread);
    let ticket = kernel.deliver(port, thread);

    assert_eq!(look(&kernel.world, other, ticket), Look::Void);
    for wrong in [
        0,
        ticket - 1,
        ticket + 1,
        ticket + (1 << PLACE_BITS),
        u64::MAX,
    ] {
        assert_eq!(look(&kernel.world, port, wrong), Look::Void, "{wrong}");
    }
    let held = Look::Held {
        thread,
        mode: Mode::Foreign,
    };
    assert_eq!(look(&kernel.world, port, ticket), held);

    assert_eq!(
        kernel.answer((port, ticket), Action::Resume),
        Answered::Runs
    );
    assert_eq!(
        kernel.answer((port, ticket), Action::Resume),
        Answered::NotFound
    );
    kernel.stop(thread);
    assert_eq!(look(&kernel.world, port, ticket), Look::Void);
    let next = kernel.deliver(port, thread);
    assert!(next > ticket, "tickets rise");
    assert_eq!(look(&kernel.world, port, ticket), Look::Void);
}

#[test]
fn a_ticket_is_void_after_a_pass_on_an_unbind_a_close_and_an_end() {
    // Pass on, to the same port at the next level.
    let mut two = two_levels();
    two.kernel.process_ports.insert(two.process, two.inner);
    two.kernel.stop(two.thread);
    let ticket = two.kernel.deliver(two.inner, two.thread);
    let moved = two.kernel.answer((two.inner, ticket), Action::PassOn);
    assert_eq!(moved, Answered::Moved(first_at(two.inner)));
    assert_eq!(look(&two.kernel.world, two.inner, ticket), Look::Void);

    // Unbind.
    let mut two = two_levels();
    two.kernel.stop(two.thread);
    let ticket = two.kernel.deliver(two.inner, two.thread);
    two.kernel.unbind_thread(two.thread);
    assert_eq!(look(&two.kernel.world, two.inner, ticket), Look::Void);
    assert_eq!(look(&two.kernel.world, two.outer, ticket), Look::Void);

    // Close, before the reaper comes.
    let mut two = two_levels();
    two.kernel.stop(two.thread);
    let ticket = two.kernel.deliver(two.inner, two.thread);
    two.kernel.close(two.inner);
    assert_eq!(look(&two.kernel.world, two.inner, ticket), Look::Void);

    // The end of the thread alone, and of the process.
    let mut served = served();
    let process = served.kernel.world.threads[&served.thread].process();
    let sibling = served.kernel.running(process);
    served.kernel.stop(served.thread);
    served.kernel.stop(sibling);
    let first = served.kernel.deliver(served.port, served.thread);
    let second = served.kernel.deliver(served.port, sibling);
    let ended = served.kernel.answer((served.port, first), Action::End);
    assert_eq!(ended, Answered::Ended);
    assert_eq!(look(&served.kernel.world, served.port, first), Look::Void);
    assert_eq!(served.kernel.line(served.port), [sibling]);
    served.kernel.end(process);
    assert_eq!(look(&served.kernel.world, served.port, second), Look::Void);
}

#[test]
fn a_ticket_does_not_find_a_new_thread_in_the_same_place() {
    let Served {
        mut kernel,
        port,
        thread,
    } = served();
    kernel.stop(thread);
    let ticket = kernel.deliver(port, thread);
    let process = kernel.world.threads[&thread].process();
    kernel.answer((port, ticket), Action::End);
    kernel.world.threads.remove(&thread);
    assert_eq!(look(&kernel.world, port, ticket), Look::Void);

    kernel.last_number = thread.get().get() + (1 << PLACE_BITS) - 1;
    let successor = kernel.running(process);
    let mask = (1 << PLACE_BITS) - 1;
    assert_eq!(successor.get().get() & mask, thread.get().get() & mask);
    kernel.stop(successor);
    let new = kernel.deliver(port, successor);

    assert_eq!(look(&kernel.world, port, ticket), Look::Void);
    assert_ne!(new, ticket);
}

#[test]
fn after_the_last_ticket_the_report_stays() {
    let Served {
        mut kernel,
        port,
        thread,
    } = served();
    let last_promised = (1 << 54) - 1;
    kernel.tickets = Tickets::starting_at(last_promised - 1);
    let process = kernel.world.threads[&thread].process();
    let (second, third) = (kernel.running(process), kernel.running(process));
    for thread in [thread, second, third] {
        kernel.stop(thread);
    }

    let first = kernel.deliver(port, thread);
    let last = kernel.deliver(port, second);
    assert_eq!((first, last), (last_promised - 1, last_promised));

    for _ in 0..3 {
        assert_eq!(kernel.receive(port), Delivery::NoTicket);
        assert!(kernel.is_readable(port));
        assert_eq!(kernel.line(port), [thread, second, third]);
    }

    // The tickets that were given out still work. An empty port says so first.
    assert_eq!(kernel.answer((port, last), Action::Resume), Answered::Runs);
    kernel.end(process);
    assert_eq!(kernel.receive(port), Delivery::Empty);
}

#[test]
fn a_port_has_a_delivery_while_a_ticket_lives() {
    let Served {
        mut kernel,
        port,
        thread,
    } = served();
    let process = kernel.world.threads[&thread].process();
    let sibling = kernel.running(process);
    let has_delivered = |kernel: &Kernel| kernel.world.ports[&port].has_delivered();
    kernel.stop(thread);
    kernel.stop(sibling);
    assert!(!has_delivered(&kernel), "reports that wait have no ticket");

    let first = kernel.deliver(port, thread);
    assert!(has_delivered(&kernel));
    let second = kernel.deliver(port, sibling);
    kernel.answer((port, first), Action::Resume);
    assert!(has_delivered(&kernel), "one of two tickets is left");
    kernel.answer((port, second), Action::End);
    assert!(!has_delivered(&kernel));

    // The reaper takes the last ticket of a closed port.
    let mut two = two_levels();
    two.kernel.stop(two.thread);
    two.kernel.deliver(two.inner, two.thread);
    two.kernel.close(two.inner);
    assert!(two.kernel.world.ports[&two.inner].has_delivered());
    two.kernel.reap(two.inner);
    assert!(!two.kernel.world.ports[&two.inner].has_delivered());
}

#[test]
fn one_port_at_two_levels_gets_a_report_once_for_each() {
    let mut two = two_levels();
    let port = two.inner;
    two.kernel.process_ports.insert(two.process, port);
    two.kernel.stop(two.thread);

    let ticket = two.kernel.deliver(port, two.thread);
    let moved = two.kernel.answer((port, ticket), Action::PassOn);
    assert_eq!(moved, Answered::Moved(first_at(port)));
    assert_eq!(two.kernel.line(port), [two.thread]);

    let ticket = two.kernel.deliver(port, two.thread);
    let moved = two.kernel.answer((port, ticket), Action::PassOn);
    assert_eq!(
        moved,
        Answered::Moved(Stopped::End(EndReason::Faulted)),
        "the second time was the last"
    );
}

#[test]
fn a_thread_that_moves_within_a_readable_port_wakes_nobody() {
    let mut two = two_levels();
    let port = two.inner;
    two.kernel.process_ports.insert(two.process, port);
    two.kernel.stop(two.thread);

    let moves = two.kernel.unbind_thread(two.thread);

    assert_eq!(moves, [(two.thread, behind_at(port))]);
    assert!(two.kernel.is_readable(port));
}

#[test]
fn a_port_becomes_readable_again_after_the_last_waiting_report() {
    let mut kernel = Kernel::new();
    let port = kernel.port();
    let process = kernel.foreign(port);
    let threads: Vec<_> = (0..3).map(|_| kernel.running(process)).collect();

    assert_eq!(kernel.stop(threads[0]), first_at(port));
    assert_eq!(kernel.stop(threads[1]), behind_at(port));
    kernel.deliver(port, threads[0]);
    assert!(kernel.is_readable(port));
    kernel.deliver(port, threads[1]);
    assert!(!kernel.is_readable(port), "a delivered report is not one");
    assert_eq!(kernel.stop(threads[2]), first_at(port));
}

#[test]
fn a_closed_port_delivers_nothing_and_is_not_readable() {
    let Served {
        mut kernel,
        port,
        thread,
    } = served();
    kernel.stop(thread);

    kernel.close(port);

    assert_eq!(kernel.line(port), [thread], "until the reaper comes");
    assert!(!kernel.is_readable(port));
    assert_eq!(kernel.receive(port), Delivery::Empty);
}

/// A handle can keep the record of a thread after its process has settled and its
/// record is gone. So these come from requests of a program and must not panic.
#[test]
fn a_thread_whose_process_is_gone_has_ended() {
    let mut kernel = Kernel::new();
    let port = kernel.port();
    let process = kernel.foreign(port);
    let created = kernel.created(process);
    let running = kernel.running(process);
    let delivered = kernel.running(process);
    kernel.stop(delivered);
    let ticket = kernel.deliver(port, delivered);

    kernel.end(process);
    kernel.world.processes.remove(&process);

    for thread in [created, running, delivered] {
        assert_eq!(kernel.request(port, thread), Request::Void);
    }
    assert_eq!(look(&kernel.world, port, ticket), Look::Void);
}

#[test]
fn every_bit_of_a_ticket_counts() {
    let Served {
        mut kernel,
        port,
        thread,
    } = served();
    kernel.stop(thread);
    let ticket = kernel.deliver(port, thread);

    for bit in 0..u64::BITS {
        let other = ticket ^ (1 << bit);
        assert_eq!(look(&kernel.world, port, other), Look::Void, "bit {bit}");
    }
}

#[test]
fn threads_with_wide_ids_have_tickets_of_their_own() {
    let mut kernel = Kernel::new();
    let port = kernel.port();
    let process = kernel.foreign(port);
    let mut last = 0;

    for place in [255, 256, 1 << PLACE_BITS, u32::MAX] {
        kernel.last_number = place - 1;
        let thread = kernel.running(process);
        kernel.stop(thread);
        let ticket = kernel.deliver(port, thread);

        assert_eq!(ticket, last + 1);
        last = ticket;
        let held = Look::Held {
            thread,
            mode: Mode::Foreign,
        };
        assert_eq!(look(&kernel.world, port, ticket), held);
    }
}

/// The receiver closes the port, and then its process ends and closes all ports.
#[test]
fn a_second_close_changes_nothing() {
    let mut two = two_levels();
    two.kernel.stop(two.thread);
    let ticket = two.kernel.deliver(two.inner, two.thread);

    for _ in 0..3 {
        two.kernel.close(two.inner);

        assert!(!is_open(&two.kernel.world, two.inner));
        assert_eq!(look(&two.kernel.world, two.inner, ticket), Look::Void);
        assert_eq!(two.kernel.line(two.inner), [two.thread]);
    }
    two.kernel.reap(two.inner);
    two.kernel.close(two.inner);
    assert_eq!(two.kernel.reap(two.inner), (vec![], vec![]));
}

/// The last answer 3 gives reason 1. A close afterward finds nobody whom it could
/// give reason 5, because the kernel ended the process in the hold of the answer.
#[test]
fn a_close_after_the_last_thread_ended_does_not_end_the_process_again() {
    let Served {
        mut kernel,
        port,
        thread,
    } = served();
    let process = kernel.world.threads[&thread].process();
    kernel.stop(thread);
    let ticket = kernel.deliver(port, thread);

    assert_eq!(kernel.answer((port, ticket), Action::End), Answered::Ended);
    assert_eq!(
        kernel.foreign_at(port),
        [process],
        "the library does not count live threads"
    );
    kernel.end(process);
    kernel.close(port);

    assert_eq!(kernel.reap(port), (vec![], vec![]));
}

/// How many records each operation asks for, for a process with 16 threads that
/// stand behind `ahead` threads of another process.
fn lookups_behind(ahead: usize) -> Vec<(&'static str, usize)> {
    let mut kernel = Kernel::new();
    let (port, around) = (kernel.port(), kernel.port());
    kernel.outer = Some(around);
    let (other, process) = (kernel.native(), kernel.native());
    kernel.process_ports.insert(other, port);
    kernel.process_ports.insert(process, port);
    for _ in 0..ahead {
        let thread = kernel.running(other);
        kernel.stop(thread);
        kernel.deliver(port, thread);
    }
    let threads: Vec<_> = (0..16).map(|_| kernel.running(process)).collect();

    let mut lookups = Vec::new();
    let mut measure = |name, kernel: &mut Kernel, operation: &mut dyn FnMut(&mut Kernel)| {
        kernel.world.lookups.set(0);
        operation(kernel);
        lookups.push((name, kernel.world.lookups.get()));
    };
    measure("stop", &mut kernel, &mut |kernel| {
        kernel.stop(threads[0]);
    });
    for &thread in &threads[1..] {
        kernel.stop(thread);
    }
    let mut ticket = 0;
    measure("receive", &mut kernel, &mut |kernel| {
        ticket = kernel.deliver(port, threads[0]);
    });
    measure("look", &mut kernel, &mut |kernel| {
        assert_ne!(look(&kernel.world, port, ticket), Look::Void);
    });
    measure("resume", &mut kernel, &mut |kernel| {
        resume(&mut kernel.world, threads[0]);
    });
    measure("next at the port", &mut kernel, &mut |kernel| {
        let next = next_standing(&kernel.world, process, At::Port(port));
        assert_eq!(next, Some(threads[1]));
    });
    measure("next at the level", &mut kernel, &mut |kernel| {
        let next = next_standing(&kernel.world, process, At::Level(Level::PROCESS));
        assert_eq!(next, Some(threads[1]));
    });
    measure("no next", &mut kernel, &mut |kernel| {
        let next = next_standing(&kernel.world, process, At::Port(around));
        assert_eq!(next, None);
    });
    measure("move", &mut kernel, &mut |kernel| {
        kernel.outward(threads[1]);
    });
    measure("end", &mut kernel, &mut |kernel| {
        kernel.end(process);
    });

    lookups
}

#[test]
fn the_threads_of_other_processes_add_only_ticket_tree_steps() {
    let alone = lookups_behind(0);
    let busy = lookups_behind(100);

    for ((name, baseline), (same, count)) in alone.into_iter().zip(busy) {
        assert_eq!(name, same);
        assert!(baseline > 0);
        match name {
            "receive" | "look" | "resume" => assert!(count <= baseline + 8, "{name}"),
            _ => assert_eq!(baseline, count, "{name}"),
        }
    }
}

#[test]
#[should_panic(expected = "is not new (ADR 0050)")]
fn a_foreign_process_is_not_created_twice() {
    let mut kernel = Kernel::new();
    let (first, second) = (kernel.port(), kernel.port());
    let process = kernel.foreign(first);

    create_foreign(&mut kernel.world, process, second);
}

/// A service with a port, and what stands there. The process of the service has
/// ended, and the reaper has not marked the port yet.
struct Unserved {
    kernel: Kernel,
    port: PortId,
    foreign: ProcessId,
    delivered: ThreadId,
    ticket: u64,
    waiting: ThreadId,
    running: ThreadId,
}

fn unserved() -> Unserved {
    let mut kernel = Kernel::new();
    let service = kernel.native();
    let port = kernel.port_of(service);
    let foreign = kernel.foreign(port);
    let [delivered, waiting, running] = [(); 3].map(|()| kernel.running(foreign));
    kernel.stop(delivered);
    kernel.stop(waiting);
    let ticket = kernel.deliver(port, delivered);
    assert!(is_open(&kernel.world, port) && kernel.is_readable(port));

    kernel.end(service);

    Unserved {
        kernel,
        port,
        foreign,
        delivered,
        ticket,
        waiting,
        running,
    }
}

#[test]
fn a_port_without_its_service_is_not_open() {
    let Unserved {
        mut kernel, port, ..
    } = unserved();

    assert!(!is_open(&kernel.world, port));
    assert!(!is_open(&kernel.world, port), "a question changes nothing");

    // The process of the receiver can be gone before a last binding is.
    let service = kernel.world.receivers[&port];
    kernel.world.processes.remove(&service);
    assert!(!is_open(&kernel.world, port));
}

#[test]
fn a_port_without_its_service_is_not_readable() {
    let Unserved {
        mut kernel,
        port,
        delivered,
        waiting,
        ..
    } = unserved();

    assert!(!kernel.is_readable(port));
    assert_eq!(kernel.line(port), [delivered, waiting]);
}

#[test]
fn a_port_without_its_service_delivers_nothing() {
    let Unserved {
        mut kernel, port, ..
    } = unserved();

    assert_eq!(kernel.receive(port), Delivery::Empty);
}

#[test]
fn a_port_without_its_service_holds_no_ticket() {
    let Unserved {
        kernel,
        port,
        ticket,
        ..
    } = unserved();

    assert_eq!(look(&kernel.world, port, ticket), Look::Void);
}

#[test]
fn a_port_without_its_service_takes_no_request() {
    let Unserved {
        mut kernel,
        port,
        delivered,
        waiting,
        running,
        ..
    } = unserved();

    for thread in [delivered, waiting, running] {
        assert_eq!(kernel.request(port, thread), Request::Void);
    }
}

#[test]
#[should_panic(expected = "is created on a closed port (ADR 0050)")]
fn a_port_without_its_service_takes_no_foreign_process() {
    let Unserved {
        mut kernel, port, ..
    } = unserved();

    kernel.foreign(port);
}

#[test]
fn a_port_without_its_service_stops_no_thread() {
    let Unserved {
        mut kernel,
        port,
        running,
        ..
    } = unserved();
    let native = kernel.native();
    kernel.process_ports.insert(native, port);
    let native = kernel.running(native);

    assert_eq!(kernel.stop(native), Stopped::End(EndReason::Faulted));
    assert_eq!(kernel.stop(running), Stopped::End(EndReason::PortClosed));

    kernel.close(port);
    assert_eq!(kernel.reap(port), (vec![], vec![]));
}

#[test]
fn a_port_without_its_service_is_passed_by_on_the_way_outward() {
    let mut kernel = Kernel::new();
    let service = kernel.native();
    let (inner, middle, around) = (kernel.port(), kernel.port_of(service), kernel.port());
    kernel.outer = Some(around);
    let process = kernel.native();
    let thread = kernel.running(process);
    kernel.thread_ports.insert(thread, inner);
    kernel.process_ports.insert(process, middle);
    kernel.stop(thread);

    kernel.end(service);

    assert_eq!(kernel.unbind_thread(thread), [(thread, first_at(around))]);
}

#[test]
fn a_port_without_its_service_has_its_work_after_the_mark() {
    let Unserved {
        mut kernel,
        port,
        foreign,
        ..
    } = unserved();

    kernel.close(port);

    assert_eq!(kernel.reap(port), (vec![foreign], vec![]));
}

#[test]
#[should_panic(expected = "is not marked and has no work (ADR 0050)")]
fn the_end_of_the_service_alone_is_no_work_for_the_reaper() {
    let Unserved {
        mut kernel, port, ..
    } = unserved();

    kernel.reap_step(port);
}

/// The threads of the service can stand at its own port, which its end closes too.
#[test]
fn a_service_that_ends_at_its_own_port_leaves_it() {
    let mut kernel = Kernel::new();
    let service = kernel.native();
    let port = kernel.port_of(service);
    kernel.process_ports.insert(service, port);
    let foreign = kernel.foreign(port);
    let threads = [kernel.running(service), kernel.running(service)];
    let child = kernel.running(foreign);
    kernel.stop(threads[0]);
    kernel.skips.insert(threads[1], port);

    assert_eq!(kernel.stop(threads[1]), Stopped::End(EndReason::Faulted));

    assert_eq!(kernel.line(port), []);
    assert_eq!(kernel.stop(child), Stopped::End(EndReason::PortClosed));
}

#[test]
fn a_foreign_process_ignores_a_port_of_its_thread() {
    let Served {
        mut kernel,
        port,
        thread,
    } = served();
    let other = kernel.port();
    let way = Way {
        ports: &[Some(other), Some(port)],
        skip: None,
    };

    assert_eq!(stop(&mut kernel.world, thread, way), first_at(port));
}

#[test]
#[should_panic(expected = "is not new (ADR 0050)")]
fn an_ended_process_does_not_become_foreign() {
    let mut kernel = Kernel::new();
    let port = kernel.port();
    let process = kernel.native();
    kernel.end(process);

    create_foreign(&mut kernel.world, process, port);
}

#[test]
#[should_panic(expected = "is not new (ADR 0050)")]
fn a_process_with_a_stopped_thread_does_not_become_foreign() {
    let mut two = two_levels();
    two.kernel.stop(two.thread);

    create_foreign(&mut two.kernel.world, two.process, two.outer);
}

#[test]
#[should_panic(expected = "is started after the end of its process (ADR 0050)")]
fn a_thread_does_not_start_when_its_process_is_gone() {
    let mut kernel = Kernel::new();
    let process = kernel.native();
    let thread = kernel.created(process);
    kernel.end(process);
    kernel.world.processes.remove(&process);

    kernel.start(thread);
}

#[test]
fn a_fault_skips_the_port_that_its_thread_serves() {
    // At the inner level, at the outer one, and at both.
    let mut two = two_levels();
    two.kernel.skips.insert(two.thread, two.inner);
    assert_eq!(two.kernel.stop(two.thread), first_at(two.outer));

    let mut two = two_levels();
    two.kernel.skips.insert(two.thread, two.outer);
    assert_eq!(two.kernel.stop(two.thread), first_at(two.inner));
    let ticket = two.kernel.deliver(two.inner, two.thread);
    assert_eq!(
        two.kernel.answer((two.inner, ticket), Action::PassOn),
        Answered::Moved(Stopped::End(EndReason::Faulted)),
        "the way outward skips it too"
    );

    let mut two = two_levels();
    two.kernel.process_ports.insert(two.process, two.inner);
    two.kernel.skips.insert(two.thread, two.inner);
    assert_eq!(
        two.kernel.stop(two.thread),
        Stopped::End(EndReason::Faulted)
    );
}

#[test]
fn a_longer_way_needs_no_other_call() {
    let mut kernel = Kernel::new();
    let ports: Vec<_> = (0..10).map(|_| kernel.port()).collect();
    let native = kernel.native();
    let thread = kernel.running(native);
    let mut way: Vec<_> = ports.iter().copied().map(Some).collect();
    way[1] = None;
    // A closed port stays in the way, and the thread passes it by.
    kernel.close(ports[4]);
    let way = Way {
        ports: &way,
        skip: Some(ports[6]),
    };

    assert_eq!(stop(&mut kernel.world, thread, way), first_at(ports[0]));
    for expected in [2, 3, 5, 7, 8, 9].map(|index| ports[index]) {
        let moved = move_outward(&mut kernel.world, thread, way);
        assert_eq!(moved, first_at(expected));
    }
    let end = move_outward(&mut kernel.world, thread, way);
    assert_eq!(end, Stopped::End(EndReason::Faulted));
}

#[test]
fn a_foreign_process_has_only_its_own_port() {
    let mut kernel = Kernel::new();
    let (own, around) = (kernel.port(), kernel.port());
    kernel.outer = Some(around);
    let process = kernel.foreign(own);
    let (first, second) = (kernel.running(process), kernel.running(process));
    assert_eq!(kernel.stop(first), first_at(own));

    kernel.close(own);

    assert_eq!(kernel.stop(second), Stopped::End(EndReason::PortClosed));
    assert_eq!(kernel.line(around), []);
}

#[test]
#[should_panic(expected = "(ADR 0050)")]
fn a_foreign_thread_cannot_stop_at_another_port() {
    let mut served = served();
    let other = served.kernel.port();
    let process = served.kernel.world.threads[&served.thread].process();
    served.kernel.process_ports.insert(process, other);

    served.kernel.stop(served.thread);
}

#[test]
#[should_panic(expected = "(ADR 0050)")]
fn an_open_port_has_no_work_for_the_reaper() {
    let mut kernel = Kernel::new();
    let port = kernel.port();

    kernel.reap_step(port);
}

#[test]
#[should_panic(expected = "(ADR 0050)")]
fn a_closed_port_takes_no_foreign_process() {
    let mut kernel = Kernel::new();
    let port = kernel.port();
    kernel.close(port);

    kernel.foreign(port);
}

fn ticket_tree<const N: usize>(keys: [u64; N]) -> (Kernel, PortId, [ThreadId; N]) {
    let mut kernel = Kernel::new();
    let port = kernel.port();
    let owner = kernel.foreign(port);
    let threads = keys.map(|ticket| {
        let thread = kernel.running(owner);
        kernel.stop(thread);
        kernel.tickets = Tickets::starting_at(ticket);
        assert_eq!(kernel.deliver(port, thread), ticket);
        thread
    });
    kernel.world.assert_ticket_trees();
    (kernel, port, threads)
}

fn resume_ticket(kernel: &mut Kernel, port: PortId, ticket: u64) {
    assert_eq!(
        kernel.answer((port, ticket), Action::Resume),
        Answered::Runs
    );
    assert_eq!(look(&kernel.world, port, ticket), Look::Void);
    kernel.world.assert_ticket_trees();
}

#[test]
fn resuming_the_only_delivery_clears_the_root() {
    let (mut kernel, port, _) = ticket_tree([1]);
    resume_ticket(&mut kernel, port, 1);
    assert_eq!(kernel.world.ports[&port].ticket_root, None);
}

#[test]
fn unlink_removes_a_nonroot_leaf() {
    let (mut kernel, port, [root, _, one]) = ticket_tree([1, 2, 3]);
    resume_ticket(&mut kernel, port, 2);
    assert_eq!(kernel.world.ports[&port].ticket_root, Some(root));
    assert_eq!(
        kernel.world.threads[&root].ticket_children.branches(),
        [None, Some(one)]
    );
}

#[test]
fn unlink_promotes_the_only_child_of_the_root() {
    let (mut kernel, port, [_, child]) = ticket_tree([1, 2]);
    resume_ticket(&mut kernel, port, 1);
    assert_eq!(kernel.world.ports[&port].ticket_root, Some(child));
    assert_eq!(
        kernel.world.threads[&child].ticket_children.branches(),
        [None, None]
    );
}

#[test]
fn unlink_promotes_the_only_child_of_an_inner_node() {
    let (mut kernel, port, [root, _, one, child]) = ticket_tree([1, 2, 3, 4]);
    resume_ticket(&mut kernel, port, 2);
    assert_eq!(
        kernel.world.threads[&root].ticket_children.branches(),
        [Some(child), Some(one)]
    );
    assert_eq!(
        kernel.world.threads[&child].ticket_children.branches(),
        [None, None]
    );
}

#[test]
fn unlink_preserves_a_sibling_when_promoting_a_direct_leaf() {
    let (mut kernel, port, [root, _, other_branch, leaf, sibling]) = ticket_tree([1, 2, 3, 4, 6]);
    resume_ticket(&mut kernel, port, 2);
    assert_eq!(
        kernel.world.threads[&root].ticket_children.branches(),
        [Some(leaf), Some(other_branch)]
    );
    assert_eq!(
        kernel.world.threads[&leaf].ticket_children.branches(),
        [None, Some(sibling)]
    );
}

#[test]
fn unlink_promotes_a_deeper_leaf_and_keeps_both_subtrees() {
    let (mut kernel, port, [_, zero, one, leaf, remaining]) = ticket_tree([1, 2, 3, 4, 5]);
    resume_ticket(&mut kernel, port, 1);
    assert_eq!(kernel.world.ports[&port].ticket_root, Some(leaf));
    assert_eq!(
        kernel.world.threads[&leaf].ticket_children.branches(),
        [Some(zero), Some(one)]
    );
    assert_eq!(
        kernel.world.threads[&zero].ticket_children.branches(),
        [None, None]
    );
    assert_eq!(
        kernel.world.threads[&one].ticket_children.branches(),
        [Some(remaining), None]
    );
}

#[test]
fn lookup_and_unlink_reach_depth_54() {
    // Set sparse keys in a synthetic insertion order to reach the depth
    // bound. Normal delivery always issues increasing tickets.
    let keys: [u64; 55] = core::array::from_fn(|depth| match depth {
        0 => 2,
        54 => 1,
        _ => 1 | (1 << depth),
    });
    let (mut kernel, port, threads) = ticket_tree(keys);
    let leaf = *threads.last().unwrap();
    let root = kernel.world.ports[&port].ticket_root;

    kernel.world.lookups.set(0);
    assert_eq!(
        tickets::find(&kernel.world, root, 1).map(|(id, _)| id),
        Some(leaf)
    );
    assert_eq!(kernel.world.lookups.get(), 55);
    kernel.world.lookups.set(0);
    assert!(tickets::find(&kernel.world, root, (1 << 54) | 1).is_none());
    assert_eq!(kernel.world.lookups.get(), 55);

    resume_ticket(&mut kernel, port, 2);
    assert_eq!(kernel.world.ports[&port].ticket_root, Some(leaf));
    let parent = threads[53];
    assert_eq!(
        kernel.world.threads[&parent].ticket_children.branches(),
        [None, None]
    );
}

#[test]
fn lookup_uses_a_short_path_with_thousands_of_live_tickets() {
    let mut kernel = Kernel::new();
    let port = kernel.port();
    let owner = kernel.foreign(port);
    let threads: Vec<_> = (0..4096)
        .map(|_| {
            let thread = kernel.running(owner);
            kernel.stop(thread);
            (thread, kernel.deliver(port, thread))
        })
        .collect();

    // Remove the root and other internal nodes with both subtrees live.
    for &(thread, ticket) in threads.iter().step_by(3) {
        assert_eq!(
            kernel.answer((port, ticket), Action::Resume),
            Answered::Runs
        );
        kernel.world.threads.remove(&thread);
    }

    for (index, &(thread, ticket)) in threads.iter().enumerate() {
        kernel.world.lookups.set(0);
        let found = look(&kernel.world, port, ticket);
        let expected = if index.is_multiple_of(3) {
            Look::Void
        } else {
            Look::Held {
                thread,
                mode: Mode::Foreign,
            }
        };
        assert_eq!(found, expected);
        assert!(
            kernel.world.lookups.get() <= 18,
            "too many record visits for {ticket}"
        );
    }
}

/// The kernel puts these into its own records, which are allocated with the
/// thread, the process, and the port.
#[test]
fn the_records_stay_small() {
    assert!(size_of::<ThreadRecord>() <= 48);
    assert!(size_of::<ProcessRecord>() <= 24);
    assert!(size_of::<PortRecord>() <= 28);
}
