//! What the two calls refuse, and in which order. A thread that waits meanwhile
//! shows that no refusal has an effect.

use abi::channel::FOREVER;
use abi::memory::Permissions;
use abi::{AxiomError, syscall, user};
use alloc::format;
use alloc::vec::Vec;

use super::{
    CHANGED, Checks, Client, ELSEWHERE, FREE, INVALID, NEW, OLD, PRIVATE, SHARED, TIMED_OUT, WAIT,
    WAKE, WOKEN, Waiter, fill, program_with_words, scope, set, some_turns, wake_now,
};
use crate::arch::paging::PageChange;
use crate::process::usermode::CODE_BASE;
use crate::tests::hooks::{is_waiting, registrations, turns_until};
use crate::tests::mem_client::PAGE;
use crate::tests::proxy::{DATA, Proxy};

/// A page that is mapped and has no permissions.
const HIDDEN: u64 = ELSEWHERE;
/// A range that is reserved.
const RESERVED: u64 = ELSEWHERE + PAGE;
/// The last page of the window, and its last word.
const LAST_PAGE: u64 = user::WINDOW_END - PAGE;
const LAST_WORD: u64 = user::WINDOW_END - 4;

/// Addresses that are no word of any program, mapped or not.
const NO_WORDS: [(&str, u64); 11] = [
    ("address 0", 0),
    ("one byte into a word", FREE + 1),
    ("two bytes", FREE + 2),
    ("three bytes", FREE + 3),
    ("the word below the window", user::WINDOW_START - 4),
    ("the end of the window", user::WINDOW_END),
    ("a word across that end", user::WINDOW_END - 2),
    ("an address between the halves", 0x0000_8000_0000_0000),
    ("the kernel half", 0xffff_8000_0000_0000),
    ("the last word of all", u64::MAX - 3),
    ("the last byte of all", u64::MAX),
];
/// Flags that do not exist. The last two have a known flag, or none, in their low
/// half.
const NO_FLAGS: [u64; 5] = [2, 3, 1 << 31, 1 << 32 | 1, 1 << 32];

/// A program for ABI version 1.0 finds neither call.
pub(super) fn versions(c: &mut Checks) {
    let (mut p, _) = Proxy::new(&[]);
    // In a program for this version, the first call would return 0, and the
    // second one too.
    let wait = p.call(WAIT, [DATA, NEW.into(), PRIVATE, 0, 0]);
    let wake = p.call(WAKE, [DATA, 1, PRIVATE, 0, 0]);
    c.check("a program for version 1.0 reaches neither call")
        .equals((wait, wake), (INVALID, INVALID));

    let mut client = program_with_words();
    let wait = client.proxy.call(WAIT, [DATA, NEW.into(), PRIVATE, 0, 0]);
    let wake = client.proxy.call(WAKE, [DATA, 1, PRIVATE, 0, 0]);
    c.check("one for this version gets an answer to both")
        .equals((wait, wake), (CHANGED, Ok(0)));
    let beyond = client
        .proxy
        .call(syscall::WAIT_SET_WAIT + 1, [FREE, 1, PRIVATE, 0, 0]);
    c.check("the number after the last call is free")
        .equals(beyond, INVALID);
}

/// A program with a page of words, a page without permissions, a reserved range,
/// and a thread that waits for the first word in both forms.
struct Bench {
    client: Client,
    waiters: [Waiter; 2],
    before: [(bool, u64); 2],
}

impl Bench {
    fn new() -> Self {
        let mut client = program_with_words();
        client.map_new(HIDDEN, PAGE).expect("map");
        fill(&mut client, HIDDEN);
        client
            .protect((HIDDEN, PAGE), Permissions::NONE)
            .expect("protect");
        client.reserve(RESERVED, PAGE).expect("reserve");
        let waiters = [PRIVATE, SHARED].map(|flags| Waiter::parked(&mut client, FREE, flags));
        let before = waiters.each_ref().map(Waiter::rest);
        Self {
            client,
            waiters,
            before,
        }
    }

    fn call(&mut self, number: u64, args: [u64; 5]) -> Result<u64, AxiomError> {
        self.client.proxy.call(number, args)
    }

    /// Checks that the two threads have noticed nothing, and wakes them.
    fn finish(mut self, c: &mut Checks) {
        some_turns();
        c.check("no refusal reaches a thread that waits").equals(
            (self.waiters.each_ref().map(Waiter::rest), registrations()),
            (self.before, 3),
        );
        let woken = [PRIVATE, SHARED].map(|flags| wake_now(&self.client, (FREE, 1, flags)));
        c.check("and it still gets its wake").equals(
            (woken, self.waiters.each_mut().map(Waiter::result)),
            ([Ok(1); 2], [WOKEN; 2]),
        );
    }
}

pub(super) fn waits(c: &mut Checks) {
    let mut b = Bench::new();
    for flags in [PRIVATE, SHARED] {
        let scope = scope(flags);
        // Another value would end the call with 0 if the word were read.
        let results: Vec<_> = NO_WORDS
            .iter()
            .map(|&(_, at)| b.call(WAIT, [at, NEW.into(), flags, 0, 0]))
            .collect();
        for (&(name, _), result) in NO_WORDS.iter().zip(results) {
            c.check(&format!("no {scope} wait at {name}"))
                .equals(result, INVALID);
        }
        for (name, at) in [
            ("in a free range", LAST_WORD),
            ("in a reserved range", RESERVED),
            ("in a page without access", HIDDEN),
        ] {
            c.check(&format!("nor {name}"))
                .equals(b.call(WAIT, [at, NEW.into(), flags, 0, 0]), INVALID);
        }

        let high = 1 << 32 | u64::from(OLD);
        c.check("nor for a value above 32 bits")
            .equals(b.call(WAIT, [FREE, high, flags, 0, 0]), INVALID);
        c.check("code can be waited for")
            .equals(b.call(WAIT, [CODE_BASE, OLD.into(), flags, 0, 0]), CHANGED);
    }
    c.check("nor with an unknown flag").equals(
        NO_FLAGS.map(|flags| b.call(WAIT, [FREE, NEW.into(), flags, 0, 0])),
        [INVALID; 5],
    );
    b.finish(c);
}

pub(super) fn wakes(c: &mut Checks) {
    let mut b = Bench::new();
    for flags in [PRIVATE, SHARED] {
        let scope = scope(flags);
        let results: Vec<_> = NO_WORDS
            .iter()
            .map(|&(_, at)| b.call(WAKE, [at, 1, flags, 0, 0]))
            .collect();
        for (&(name, _), result) in NO_WORDS.iter().zip(results) {
            c.check(&format!("no {scope} wake at {name}"))
                .equals(result, INVALID);
        }
        c.check("nor with a count of 0, or above 32 bits").equals(
            [0, 1 << 32, 1 << 32 | 1, u64::MAX]
                .map(|count| b.call(WAKE, [FREE, count, flags, 0, 0])),
            [INVALID; 4],
        );

        // A private wake only names an address.
        let wanted = if flags == PRIVATE { Ok(0) } else { INVALID };
        for (name, at) in [
            ("a free range", LAST_WORD),
            ("a reserved range", RESERVED),
            ("a page without access", HIDDEN),
            ("code", CODE_BASE),
        ] {
            c.check(&format!("a {scope} wake in {name}"))
                .equals(b.call(WAKE, [at, 1, flags, 0, 0]), wanted);
        }
    }
    c.check("no wake with an unknown flag").equals(
        NO_FLAGS.map(|flags| b.call(WAKE, [FREE, 1, flags, 0, 0])),
        [INVALID; 5],
    );
    b.finish(c);

    let mut client = program_with_words();
    client.map_new(LAST_PAGE, PAGE).expect("map the last page");
    fill(&mut client, LAST_PAGE);
    for flags in [PRIVATE, SHARED] {
        let mut waiter = Waiter::parked(&mut client, LAST_WORD, flags);
        let woken = client.proxy.call(WAKE, [LAST_WORD, 1, flags, 0, 0]);
        c.check(&format!(
            "the last word of the window works like any other, {}",
            scope(flags)
        ))
        .equals((woken, waiter.result()), (WOKEN, WOKEN));
    }
}

/// Two failures at once. The first row of the record wins.
pub(super) fn pairs(c: &mut Checks) {
    let mut client = program_with_words();
    let space = client.hooks();
    for flags in [PRIVATE, SHARED] {
        let scope = scope(flags);
        c.check(&format!(
            "a {scope} wait: another value counts before the deadline"
        ))
        .equals(
            client.proxy.call(WAIT, [FREE, NEW.into(), flags, 0, 0]),
            CHANGED,
        );

        space.change(FREE, PageChange::Leave);
        c.check("a bad argument counts before an absent page")
            .equals(
                [
                    [FREE, OLD.into(), flags | 2, 0, 0],
                    [FREE + 1, OLD.into(), flags, 0, 0],
                    [FREE, 1 << 32, flags, 0, 0],
                ]
                .map(|args| client.proxy.call(WAIT, args)),
                [INVALID; 3],
            );
        set_absent(&mut client);
        c.check("an absent page counts before the value").equals(
            client.proxy.call(WAIT, [FREE, OLD.into(), flags, 0, 0]),
            TIMED_OUT,
        );
        space.change(FREE, PageChange::Arrive);
        c.check("which is another one once the page is there")
            .equals(
                client.proxy.call(WAIT, [FREE, OLD.into(), flags, 0, 0]),
                CHANGED,
            );
        set(&mut client, FREE, OLD);

        let mut unmapped = program_with_words();
        let space = unmapped.hooks();
        let mut waiter = Waiter::new(&mut unmapped);
        space.change(FREE, PageChange::Leave);
        waiter.post([FREE, OLD.into(), flags, FOREVER, 0]);
        let waits = turns_until(|| is_waiting(waiter.thread.slot));
        space.refuse();
        space.unmap(FREE);
        c.check("a page that is unmapped counts before one that nobody can supply")
            .equals((waits, waiter.finish()), (true, INVALID));
    }
}

/// Gives the first word another value while its page is absent.
fn set_absent(client: &mut Client) {
    let space = client.hooks();
    space.change(FREE, PageChange::Arrive);
    set(client, FREE, NEW);
    space.change(FREE, PageChange::Leave);
}
