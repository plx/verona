//! Standard families and opaque sequence treatment (#1058).
#![cfg(test)]

use std::{
    borrow::Cow,
    cell::Cell,
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, LinkedList, VecDeque},
    ffi::{CString, OsStr, OsString},
    fmt, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    num::{NonZeroI8, NonZeroU8, NonZeroU16, NonZeroU32, Saturating, Wrapping},
    ops::Bound,
    path::{Path, PathBuf},
    range,
    rc::Rc,
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};
use verona_log::{
    Context, CorrelationInput, CorrelationWriter, Loggable, Placeholder, RenderResult, Visible,
    policy::{Fixed, Inherit, Permits, Private, Public, Request, Rules, SensitiveMask},
    render,
};
use verona_types::secret::REDACTED;

fn opaque<T: Loggable + ?Sized>(value: &T) {
    assert_eq!(render(&Context::strict(), value), REDACTED);
    #[cfg(all(debug_assertions, feature = "dev-disclosure", feature = "test-support"))]
    assert_eq!(
        render(&verona_log::TestContext::development(), value),
        REDACTED
    );
}

#[test]
fn buffer_shapes_hide_even_empty_and_forwarded_contents() {
    let bytes = [65_u8, 66];
    opaque(&bytes);
    opaque(&bytes[..]);
    opaque(&&bytes[..]);
    opaque(&Box::new(bytes));
    opaque(&Vec::<u8>::new());
    opaque(&Vec::<Vec<u8>>::new());
    opaque(&vec![bytes.to_vec()]);
    opaque(&[-1_i8, 1]);
    opaque(&[65_u16, 66]);
    opaque(&['a', 'b']);
    opaque(&Vec::<char>::new());
    opaque(&Cow::<[u8]>::Owned(bytes.to_vec()));
    opaque(&Cow::Borrowed(bytes.as_slice()));
    opaque(&[&bytes[0]]);
    opaque(&[Box::new('x')]);
    opaque(&[Rc::new(10_i8)]);
    opaque(&[Arc::new(11_u16)]);
    opaque(&[Cow::Borrowed(&bytes[0])]);
    opaque(&[Reverse(Wrapping(Saturating(12_u8)))]);
    opaque(&vec![NonZeroI8::MIN]);
    opaque(&vec![NonZeroU8::MAX]);
    opaque(&vec![NonZeroU16::MIN]);
    opaque(&VecDeque::from(bytes));
    opaque(&LinkedList::from(bytes));
    opaque(&BinaryHeap::from(bytes));
    opaque(&BTreeSet::from(bytes));
    opaque(&HashSet::from(bytes));
    opaque(&HashSet::<u8>::with_capacity(8192));
}

#[test]
fn counts_remain_public_individually_and_in_ordinary_sequences() {
    let ctx = Context::strict();
    assert_eq!(render(&ctx, &65_u8), "65");
    assert_eq!(render(&ctx, &Wrapping(-1_i8)), "-1");
    assert_eq!(render(&ctx, &Saturating(65_u16)), "65");
    assert_eq!(render(&ctx, &NonZeroU8::MAX), "255");
    assert_eq!(render(&ctx, &vec![NonZeroU32::MIN]), "[1]");
    assert_eq!(render(&ctx, &vec![Arc::new(42_usize)]), "[42]");
    assert_eq!(render(&ctx, &[1_u32, 2][..]), "[1, 2]");
    assert_eq!(render(&ctx, &vec![vec![1_u64, 2]]), "[[1, 2]]");
}

#[cfg(feature = "test-support")]
#[test]
fn numeric_wrappers_preserve_signed_width_and_masking() {
    use verona_log::render_message;
    let ctx = Context::strict();
    let n = Box::new(Reverse(Wrapping(Saturating(NonZeroI8::new(-1).unwrap()))));
    let reference = Cow::Borrowed(&n);
    let float = Rc::new(Arc::new(1.25_f32));
    assert_eq!(
        render_message!(ctx, "{n:x} {reference:04X} {float:.2}", n, reference, float),
        "ff 00FF 1.25"
    );
    assert_eq!(render_message!(ctx, "{n:#08x}", sensitive!(n)), REDACTED);
}

#[test]
fn a_missing_key_or_invalid_domain_stops_before_borrowing_an_owned_cow() {
    struct Id<const VALID: bool>;
    struct Owned;
    impl<const VALID: bool> ToOwned for Id<VALID> {
        type Owned = Owned;
        fn to_owned(&self) -> Owned {
            Owned
        }
    }
    impl<const VALID: bool> std::borrow::Borrow<Id<VALID>> for Owned {
        fn borrow(&self) -> &Id<VALID> {
            panic!("borrowed without a usable key and domain")
        }
    }
    impl<const VALID: bool> Loggable for Id<VALID> {
        type Policy = Rules<verona_log::policy::Sensitive, verona_log::policy::Correlate>;
        fn write_visible(&self, _: &mut Visible<'_>) -> RenderResult {
            panic!("hidden")
        }
    }
    impl<const VALID: bool> CorrelationInput for Id<VALID> {
        const DOMAIN: &'static str = if VALID {
            "test/wrapped/v1"
        } else {
            "unversioned"
        };
        fn encode(&self, _: &mut CorrelationWriter<'_>) -> RenderResult {
            panic!("invalid correlation request")
        }
    }
    let id = Cow::<Id<true>>::Owned(Owned);
    assert_eq!(render(&Context::strict(), &id), REDACTED);
    #[cfg(feature = "test-support")]
    {
        let keyed = verona_log::TestContext::strict_with_key([7; 32]);
        let invalid = Wrapping(Rc::new(Cow::<Id<false>>::Owned(Owned)));
        assert_eq!(render(&keyed, &invalid), REDACTED);
        assert_eq!(verona_log::render_as!(keyed, sensitive!(id)), REDACTED);
    }
}

#[test]
fn opaque_elements_never_receive_a_visit() {
    struct Byte;

    impl Loggable for Byte {
        type Policy = <<u8 as Loggable>::Policy as Permits<u8, Request<Private>>>::Applied;

        fn write_visible(&self, _: &mut Visible<'_>) -> RenderResult {
            panic!("the sequence policy must survive an applied request")
        }
    }

    opaque(&VecDeque::from([Box::new(Byte)]));
    let mut byte = 42_u8;
    opaque(&[&mut byte]);
    opaque(&Box::<[char]>::from(['λ']));
    opaque(&Rc::<[i8]>::from([-1]));
    opaque(&Arc::<[u16]>::from([65]));
    opaque(&[Cow::<u8>::Owned(65)]);
    opaque(&[Cow::Borrowed(&[65_u8][..])]);
    opaque(&Vec::<[u16; 0]>::new());
    opaque(&[[0_u8; 0]; 2]);
    opaque(&[0_u8; 0]);
}

#[test]
fn forwarding_preserves_generic_requests_replacements_and_domains() {
    #[derive(Clone)]
    struct Ticket;
    impl Loggable for Ticket {
        type Policy = Rules<Private, Fixed>;

        fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
            out.text("visible")
        }
    }
    impl Placeholder for Ticket {
        const PLACEHOLDER: &'static str = "<ticket>";
    }
    impl CorrelationInput for Ticket {
        const DOMAIN: &'static str = "test/ticket/v1";
        fn encode(&self, _: &mut CorrelationWriter<'_>) -> RenderResult {
            panic!("fixed replacement must never encode")
        }
    }

    fn check<T: Placeholder + CorrelationInput>(value: &T) {
        assert_eq!(T::DOMAIN, Ticket::DOMAIN);
        assert_eq!(T::PLACEHOLDER, Ticket::PLACEHOLDER);
        assert_eq!(render(&Context::strict(), value), Ticket::PLACEHOLDER);
        #[cfg(all(debug_assertions, feature = "test-support", feature = "dev-disclosure"))]
        assert_eq!(
            render(&verona_log::TestContext::development(), value),
            "visible"
        );
    }
    check(&Cow::Borrowed(&Ticket));
    check(&Cow::<Ticket>::Owned(Ticket));
    check(&Box::new(Rc::new(Arc::new(Reverse(Wrapping(Saturating(
        Ticket,
    )))))));
}

#[cfg(feature = "test-support")]
#[test]
fn wrapped_numeric_id_keeps_one_unformatted_tag() {
    use verona_log::policy::{Correlate, Sensitive};
    use verona_log::{Numeric, TestContext, render_message};

    #[derive(Clone)]
    struct Id<'a>(&'a Cell<u8>);
    impl Loggable for Id<'_> {
        type Policy = Rules<Sensitive, Correlate>;
        fn write_visible(&self, _: &mut Visible<'_>) -> RenderResult {
            panic!("sensitive identifier")
        }
    }
    impl Numeric for Id<'_> {
        type Primitive = i8;
    }
    impl CorrelationInput for Id<'_> {
        const DOMAIN: &'static str = "test/wrapped-number/v1";
        fn encode(&self, input: &mut CorrelationWriter<'_>) -> RenderResult {
            self.0.set(self.0.get() + 1);
            input.component(b"ticket")
        }
    }
    let ctx = TestContext::strict_with_key([7; 32]);
    let encodes = Cell::new(0);
    let tag = render(&ctx, &Id(&encodes));
    assert!(tag.starts_with("tag:"));
    assert_eq!(encodes.replace(0), 1);
    let id = Rc::new(Reverse(Saturating(Cow::<Id<'_>>::Owned(Id(&encodes)))));
    assert_eq!(
        render_message!(ctx, "{id} {id:#064x} {id:#064X}", id),
        format!("{tag} {tag} {tag}")
    );
    assert_eq!(render_message!(ctx, "{id:#064X}", sensitive!(id)), REDACTED);
    assert_eq!(encodes.get(), 1);
}

#[test]
fn generic_containers_support_both_required_requests() {
    fn requests<T: Loggable + ?Sized>() {
        fn permits<U: Loggable, R>()
        where
            U::Policy: Permits<U, R>,
        {
        }
        permits::<Vec<&T>, Inherit>();
        permits::<Vec<&T>, SensitiveMask>();
        permits::<&Box<T>, Inherit>();
        permits::<&Box<T>, SensitiveMask>();
    }
    requests::<[u8]>();
}

#[test]
fn variants_and_tuple_fields_have_independent_policies() {
    let ctx = Context::strict();
    let record = (
        Some("path"),
        Err::<u32, _>(vec![65_u8]),
        Ok::<_, String>(5),
        None::<String>,
    );
    assert_eq!(
        render(&ctx, &record),
        format!("(Some({REDACTED}), Err({REDACTED}), Ok(5), None)")
    );
    #[cfg(all(debug_assertions, feature = "test-support", feature = "dev-disclosure"))]
    assert_eq!(
        render(&verona_log::TestContext::development(), &record),
        format!("(Some(\"path\"), Err({REDACTED}), Ok(5), None)")
    );
    assert_eq!(render(&ctx, &(3,)), "(3,)");
    let dozen = (1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, false);
    assert_eq!(
        render(&ctx, &dozen),
        "(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, false)"
    );
    assert_eq!(
        render(&ctx, &Bound::Included("private")),
        format!("Included({REDACTED})")
    );
    assert_eq!(render(&ctx, &Bound::Excluded(5)), "Excluded(5)");
    assert_eq!(render(&ctx, &Bound::<String>::Unbounded), "Unbounded");
}

#[test]
fn ranges_render_endpoints_without_consuming_them() {
    let ctx = Context::strict();
    let inclusive = 1..=3;
    assert_eq!(render(&ctx, &inclusive), "1..=3");
    assert_eq!(inclusive.collect::<Vec<_>>(), [1, 2, 3]);
    assert_eq!(render(&ctx, &("a".."b")), format!("{REDACTED}..{REDACTED}"));
    assert_eq!(render(&ctx, &(1..)), "1..");
    assert_eq!(render(&ctx, &(..5)), "..5");
    assert_eq!(render(&ctx, &(..=5)), "..=5");
    assert_eq!(render(&ctx, &(..)), "..");
    assert_eq!(render(&ctx, &range::Range::from(1..3)), "1..3");
    assert_eq!(render(&ctx, &range::RangeFrom::from(1..)), "1..");
    assert_eq!(render(&ctx, &range::RangeInclusive::from(1..=3)), "1..=3");
    assert_eq!(render(&ctx, &range::RangeToInclusive::from(..=3)), "..=3");
}

#[test]
fn maps_keep_pairs_including_repeated_masked_keys() {
    let ctx = Context::strict();
    let pairs = [("alpha", 1), ("beta", 2)];
    let forward = format!("[({REDACTED}, 1), ({REDACTED}, 2)]");
    let reverse = format!("[({REDACTED}, 2), ({REDACTED}, 1)]");
    let ordered = BTreeMap::from(pairs);
    assert_eq!(render(&ctx, &ordered), forward);
    let arbitrary = render(&ctx, &HashMap::from(pairs));
    assert!(arbitrary == forward || arbitrary == reverse);
    assert_eq!(
        render(&ctx, &HashSet::from(["a", "b"])),
        format!("[{REDACTED}, {REDACTED}]")
    );
    assert_eq!(
        render(&ctx, &BTreeMap::from([(7, [65_u8])])),
        format!("[(7, {REDACTED})]")
    );
    #[cfg(all(debug_assertions, feature = "test-support", feature = "dev-disclosure"))]
    assert_eq!(
        render(&verona_log::TestContext::development(), &ordered),
        r#"[("alpha", 1), ("beta", 2)]"#
    );
}

#[test]
fn sparse_tables_do_not_scan_for_an_entry() {
    #[derive(Eq, PartialEq, Hash)]
    struct Entry(u32);
    impl Loggable for Entry {
        type Policy = Rules<Public>;

        fn write_visible(&self, _: &mut Visible<'_>) -> RenderResult {
            panic!("large hash tables must be omitted before iteration")
        }
    }
    let ctx = Context::strict();
    let mut map = HashMap::with_capacity(8192);
    map.insert("key", Entry(1));
    assert_eq!(render(&ctx, &map), "[…]");
    let mut set = HashSet::with_capacity(8192);
    set.insert(Entry(2));
    assert_eq!(render(&ctx, &set), "[…]");
}

#[test]
fn ordinary_collections_stop_at_the_shared_limits() {
    let ctx = Context::strict();
    assert_eq!(render(&ctx, &VecDeque::from([1, 2])), "[1, 2]");
    assert_eq!(render(&ctx, &LinkedList::from([1, 2])), "[1, 2]");
    assert_eq!(render(&ctx, &BinaryHeap::from([1])), "[1]");
    assert_eq!(render(&ctx, &BTreeSet::from([2, 1])), "[1, 2]");
    assert_eq!(render(&ctx, &Vec::<u32>::new()), "[]");
    let sixteen = (0..16).collect::<Vec<_>>();
    let all = "0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15";
    assert_eq!(render(&ctx, &sixteen), format!("[{all}]"));
    assert_eq!(
        render(&ctx, &(0..1000).collect::<Vec<_>>()),
        format!("[{all}, …]")
    );
    let map = (0..17).map(|n| (n, 0)).collect::<BTreeMap<_, _>>();
    let pairs = render(&ctx, &map);
    assert_eq!(pairs.matches('(').count(), 16);
    assert!(pairs.ends_with("(15, 0), …]"));
}

#[test]
fn recursive_structures_keep_their_delimiters_at_the_depth_limit() {
    struct Node(Cell<usize>);
    impl Loggable for Node {
        type Policy = Rules<Public>;
        fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
            self.0.set(self.0.get() + 1);
            assert!(self.0.get() <= 3);
            out.child(&[self])
        }
    }
    let node = Node(Cell::new(0));
    let ctx = Context::strict();
    assert_eq!(render(&ctx, &node), "[[[…]]]");
    let nested = Some(Some(Some(Some(Some((1, 2))))));
    assert_eq!(render(&ctx, &nested), "Some(Some(Some(Some(Some((…))))))");
    assert_eq!(node.0.get(), 3);
}

#[test]
fn durations_use_exact_nanoseconds_and_wall_clock_values_are_private() {
    let ctx = Context::strict();
    let duration = Duration::new(3, 25);
    assert_eq!(render(&ctx, &duration), "3000000025");
    assert_eq!(
        render(&ctx, &Duration::MAX),
        Duration::MAX.as_nanos().to_string()
    );
    let second = Duration::from_secs(1);
    for (time, expected) in [
        (UNIX_EPOCH - second, "-1000000000"),
        (UNIX_EPOCH, "0"),
        (UNIX_EPOCH + second, "1000000000"),
    ] {
        private(&time, expected);
    }
}

fn private<T: Loggable + ?Sized>(value: &T, expected: &str) {
    assert_eq!(render(&Context::strict(), value), REDACTED);
    #[cfg(all(debug_assertions, feature = "test-support", feature = "dev-disclosure"))]
    assert_eq!(
        render(&verona_log::TestContext::development(), value),
        expected
    );
    assert_ne!(expected, REDACTED);
}

#[test]
fn paths_os_and_c_strings_are_private_and_bounded() {
    private(Path::new("a/b"), "a/b");
    private(&PathBuf::from("a/b"), "a/b");
    private(OsStr::new("a\nb"), "a\\nb");
    private(&OsString::from("a\nb"), "a\\nb");
    private(c"a\nb", "a\\nb");
    private(&CString::new([b'a', 255, b'b']).unwrap(), "a�b");
    let huge = CString::new(vec![255; 8192]).unwrap();
    private(huge.as_c_str(), &format!("{}…", "�".repeat(340)));
    let large = "🧪".repeat(1000);
    private(Path::new(&large), &format!("{}…", "🧪".repeat(255)));
}

#[test]
fn network_addresses_are_private() {
    let v4 = Ipv4Addr::LOCALHOST;
    let v6 = Ipv6Addr::LOCALHOST;
    private(&v4, "127.0.0.1");
    private(&v6, "::1");
    private(&IpAddr::V6(v6), "::1");
    private(&SocketAddrV4::new(v4, 42), "127.0.0.1:42");
    private(&SocketAddrV6::new(v6, 42, 0, 0), "[::1]:42");
    private(&SocketAddr::from((v4, 42)), "127.0.0.1:42");
}

#[test]
fn io_errors_reveal_only_kind_and_optional_code() {
    struct Detail;
    impl fmt::Display for Detail {
        fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
            panic!("formatted a private cause")
        }
    }
    impl fmt::Debug for Detail {
        fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
            panic!("debugged a private cause")
        }
    }
    impl std::error::Error for Detail {}
    let ctx = Context::strict();
    let kind = io::ErrorKind::InvalidData;
    assert_eq!(render(&ctx, &kind), kind.to_string());
    let custom = io::Error::new(kind, Detail);
    assert_eq!(render(&ctx, &custom), kind.to_string());
    let raw = io::Error::from_raw_os_error(2);
    assert_eq!(render(&ctx, &raw), format!("{} (os error 2)", raw.kind()));
}
