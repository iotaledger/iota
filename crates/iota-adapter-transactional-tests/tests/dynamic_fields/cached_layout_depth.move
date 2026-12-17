// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

// Field<u8, D126> has value depth 129, one more than the value depth limit,
// so `borrow_too_deep` aborts with EBCSSerializationFailure (3), also after
// `borrow_deepest` has used the layouts of its inner types.

//# init --addresses test=0x0 --accounts A

//# publish
module test::m {
use iota::dynamic_field;

public struct Vault has key { id: UID }

public struct D0 has copy, drop, store { v: u8 }
public struct D1 has copy, drop, store { v: D0 }
public struct D2 has copy, drop, store { v: D1 }
public struct D3 has copy, drop, store { v: D2 }
public struct D4 has copy, drop, store { v: D3 }
public struct D5 has copy, drop, store { v: D4 }
public struct D6 has copy, drop, store { v: D5 }
public struct D7 has copy, drop, store { v: D6 }
public struct D8 has copy, drop, store { v: D7 }
public struct D9 has copy, drop, store { v: D8 }
public struct D10 has copy, drop, store { v: D9 }
public struct D11 has copy, drop, store { v: D10 }
public struct D12 has copy, drop, store { v: D11 }
public struct D13 has copy, drop, store { v: D12 }
public struct D14 has copy, drop, store { v: D13 }
public struct D15 has copy, drop, store { v: D14 }
public struct D16 has copy, drop, store { v: D15 }
public struct D17 has copy, drop, store { v: D16 }
public struct D18 has copy, drop, store { v: D17 }
public struct D19 has copy, drop, store { v: D18 }
public struct D20 has copy, drop, store { v: D19 }
public struct D21 has copy, drop, store { v: D20 }
public struct D22 has copy, drop, store { v: D21 }
public struct D23 has copy, drop, store { v: D22 }
public struct D24 has copy, drop, store { v: D23 }
public struct D25 has copy, drop, store { v: D24 }
public struct D26 has copy, drop, store { v: D25 }
public struct D27 has copy, drop, store { v: D26 }
public struct D28 has copy, drop, store { v: D27 }
public struct D29 has copy, drop, store { v: D28 }
public struct D30 has copy, drop, store { v: D29 }
public struct D31 has copy, drop, store { v: D30 }
public struct D32 has copy, drop, store { v: D31 }
public struct D33 has copy, drop, store { v: D32 }
public struct D34 has copy, drop, store { v: D33 }
public struct D35 has copy, drop, store { v: D34 }
public struct D36 has copy, drop, store { v: D35 }
public struct D37 has copy, drop, store { v: D36 }
public struct D38 has copy, drop, store { v: D37 }
public struct D39 has copy, drop, store { v: D38 }
public struct D40 has copy, drop, store { v: D39 }
public struct D41 has copy, drop, store { v: D40 }
public struct D42 has copy, drop, store { v: D41 }
public struct D43 has copy, drop, store { v: D42 }
public struct D44 has copy, drop, store { v: D43 }
public struct D45 has copy, drop, store { v: D44 }
public struct D46 has copy, drop, store { v: D45 }
public struct D47 has copy, drop, store { v: D46 }
public struct D48 has copy, drop, store { v: D47 }
public struct D49 has copy, drop, store { v: D48 }
public struct D50 has copy, drop, store { v: D49 }
public struct D51 has copy, drop, store { v: D50 }
public struct D52 has copy, drop, store { v: D51 }
public struct D53 has copy, drop, store { v: D52 }
public struct D54 has copy, drop, store { v: D53 }
public struct D55 has copy, drop, store { v: D54 }
public struct D56 has copy, drop, store { v: D55 }
public struct D57 has copy, drop, store { v: D56 }
public struct D58 has copy, drop, store { v: D57 }
public struct D59 has copy, drop, store { v: D58 }
public struct D60 has copy, drop, store { v: D59 }
public struct D61 has copy, drop, store { v: D60 }
public struct D62 has copy, drop, store { v: D61 }
public struct D63 has copy, drop, store { v: D62 }
public struct D64 has copy, drop, store { v: D63 }
public struct D65 has copy, drop, store { v: D64 }
public struct D66 has copy, drop, store { v: D65 }
public struct D67 has copy, drop, store { v: D66 }
public struct D68 has copy, drop, store { v: D67 }
public struct D69 has copy, drop, store { v: D68 }
public struct D70 has copy, drop, store { v: D69 }
public struct D71 has copy, drop, store { v: D70 }
public struct D72 has copy, drop, store { v: D71 }
public struct D73 has copy, drop, store { v: D72 }
public struct D74 has copy, drop, store { v: D73 }
public struct D75 has copy, drop, store { v: D74 }
public struct D76 has copy, drop, store { v: D75 }
public struct D77 has copy, drop, store { v: D76 }
public struct D78 has copy, drop, store { v: D77 }
public struct D79 has copy, drop, store { v: D78 }
public struct D80 has copy, drop, store { v: D79 }
public struct D81 has copy, drop, store { v: D80 }
public struct D82 has copy, drop, store { v: D81 }
public struct D83 has copy, drop, store { v: D82 }
public struct D84 has copy, drop, store { v: D83 }
public struct D85 has copy, drop, store { v: D84 }
public struct D86 has copy, drop, store { v: D85 }
public struct D87 has copy, drop, store { v: D86 }
public struct D88 has copy, drop, store { v: D87 }
public struct D89 has copy, drop, store { v: D88 }
public struct D90 has copy, drop, store { v: D89 }
public struct D91 has copy, drop, store { v: D90 }
public struct D92 has copy, drop, store { v: D91 }
public struct D93 has copy, drop, store { v: D92 }
public struct D94 has copy, drop, store { v: D93 }
public struct D95 has copy, drop, store { v: D94 }
public struct D96 has copy, drop, store { v: D95 }
public struct D97 has copy, drop, store { v: D96 }
public struct D98 has copy, drop, store { v: D97 }
public struct D99 has copy, drop, store { v: D98 }
public struct D100 has copy, drop, store { v: D99 }
public struct D101 has copy, drop, store { v: D100 }
public struct D102 has copy, drop, store { v: D101 }
public struct D103 has copy, drop, store { v: D102 }
public struct D104 has copy, drop, store { v: D103 }
public struct D105 has copy, drop, store { v: D104 }
public struct D106 has copy, drop, store { v: D105 }
public struct D107 has copy, drop, store { v: D106 }
public struct D108 has copy, drop, store { v: D107 }
public struct D109 has copy, drop, store { v: D108 }
public struct D110 has copy, drop, store { v: D109 }
public struct D111 has copy, drop, store { v: D110 }
public struct D112 has copy, drop, store { v: D111 }
public struct D113 has copy, drop, store { v: D112 }
public struct D114 has copy, drop, store { v: D113 }
public struct D115 has copy, drop, store { v: D114 }
public struct D116 has copy, drop, store { v: D115 }
public struct D117 has copy, drop, store { v: D116 }
public struct D118 has copy, drop, store { v: D117 }
public struct D119 has copy, drop, store { v: D118 }
public struct D120 has copy, drop, store { v: D119 }
public struct D121 has copy, drop, store { v: D120 }
public struct D122 has copy, drop, store { v: D121 }
public struct D123 has copy, drop, store { v: D122 }
public struct D124 has copy, drop, store { v: D123 }
public struct D125 has copy, drop, store { v: D124 }
public struct D126 has copy, drop, store { v: D125 }

public fun create(ctx: &mut TxContext) {
    transfer::share_object(Vault { id: object::new(ctx) });
}

// Field<u8, D125> has depth 128: its layouts are valid, then the missing
// field aborts with EFieldDoesNotExist (1).
public fun borrow_deepest(vault: &Vault) {
    let _ = dynamic_field::borrow<u8, D125>(&vault.id, 0u8);
}

// Field<u8, D126> has depth 129: building its layout fails, aborting with
// EBCSSerializationFailure (3).
public fun borrow_too_deep(vault: &Vault) {
    let _ = dynamic_field::borrow<u8, D126>(&vault.id, 1u8);
}
}

//# run test::m::create --sender A

// Too deep: abort code 3.
//# run test::m::borrow_too_deep --sender A --args object(2,0)

// Again: abort code 3.
//# run test::m::borrow_too_deep --sender A --args object(2,0)

// Deepest allowed field, missing: abort code 1.
//# run test::m::borrow_deepest --sender A --args object(2,0)

// Too deep: abort code 3.
//# run test::m::borrow_too_deep --sender A --args object(2,0)
