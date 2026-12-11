// Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//! The line icons of the demo, all drawn on a 24 by 24 grid.

const SHAPES = {
    key: (
        <>
            <circle cx="8" cy="12" r="4" />
            <path d="M12 12h9M18 12v3.5M21 12v2.5" />
        </>
    ),
    hash: <path d="M9 4 7 20M17 4l-2 16M4 9h17M3 15h17" />,
    // An address: a hollow hexagon.
    hex: <path d="M12 3l8 4.5v9L12 21l-8-4.5v-9L12 3Z" />,
    // An object in the ledger: the hexagon with a core.
    object: (
        <>
            <path d="M12 3l8 4.5v9L12 21l-8-4.5v-9L12 3Z" />
            <circle cx="12" cy="12" r="2.5" />
        </>
    ),
    plane: <path d="M4 12 20 4l-5 16-3.5-7L4 12Z" />,
    shield: (
        <>
            <path d="M12 3 5 6v5.5c0 4.3 2.9 7.7 7 9.5 4.1-1.8 7-5.2 7-9.5V6l-7-3Z" />
            <path d="m9 12 2.2 2.2L15 10" />
        </>
    ),
    code: <path d="M8 7 3 12l5 5M16 7l5 5-5 5M13.5 5l-3 14" />,
    node: (
        <>
            <rect x="3" y="4" width="18" height="7" rx="2" />
            <rect x="3" y="13" width="18" height="7" rx="2" />
            <path d="M7 7.5h.01M7 16.5h.01M11 7.5h6M11 16.5h6" />
        </>
    ),
    wallet: (
        <>
            <path d="M4 7.5A2.5 2.5 0 0 1 6.5 5H18v3M4 7.5V17a2 2 0 0 0 2 2h14V8H6.5A2.5 2.5 0 0 1 4 7.5Z" />
            <path d="M16 13.5h.01" />
        </>
    ),
    envelope: (
        <>
            <rect x="3" y="5" width="18" height="14" rx="2" />
            <path d="m3.5 7 8.5 6 8.5-6" />
        </>
    ),
    pen: <path d="M3 18c2.5-5 4-10 6-10s1 7 3.5 7 2-3.5 3.5-3.5S17.5 14 21 14" />,
    coins: (
        <>
            <ellipse cx="12" cy="7" rx="7" ry="3" />
            <path d="M5 7v5c0 1.7 3.1 3 7 3s7-1.3 7-3V7M5 12v5c0 1.7 3.1 3 7 3s7-1.3 7-3v-5" />
        </>
    ),
    password: (
        <>
            <rect x="3" y="7" width="18" height="10" rx="3" />
            <path d="M8 12h.01M12 12h.01M16 12h.01" strokeWidth="2.5" />
        </>
    ),
    swap: <path d="M4 8h15M15 4l4 4-4 4M20 16H5M9 12l-4 4 4 4" />,
    upload: <path d="M12 16V5M7.5 9.5 12 5l4.5 4.5M5 19h14" />,
    globe: (
        <>
            <circle cx="12" cy="12" r="8.5" />
            <path d="M3.5 12h17M12 3.5c3 3 3 14 0 17M12 3.5c-3 3-3 14 0 17" />
        </>
    ),
    clock: (
        <>
            <circle cx="12" cy="12" r="8.5" />
            <path d="M12 7v5l3 2" />
        </>
    ),
    once: (
        <>
            <circle cx="12" cy="12" r="8.5" />
            <path d="M12 8.5v7M10.5 9.5l1.5-1" />
        </>
    ),
    search: (
        <>
            <circle cx="11" cy="11" r="6" />
            <path d="m20 20-4.5-4.5" />
        </>
    ),
    equals: <path d="M6 9h12M6 15h12" />,
    atom: (
        <>
            <circle cx="12" cy="12" r="2" />
            <ellipse cx="12" cy="12" rx="9.5" ry="4" />
            <ellipse cx="12" cy="12" rx="9.5" ry="4" transform="rotate(60 12 12)" />
            <ellipse cx="12" cy="12" rx="9.5" ry="4" transform="rotate(120 12 12)" />
        </>
    ),
    flag: <path d="M6 21V4M6 5h11l-2 3.5 2 3.5H6" />,
    pin: (
        <>
            <path d="M12 21s-6-5.2-6-10a6 6 0 1 1 12 0c0 4.8-6 10-6 10Z" />
            <circle cx="12" cy="11" r="2" />
        </>
    ),
    warn: <path d="M12 4 3 19h18L12 4ZM12 10v4M12 16.5h.01" />,
    check: (
        <>
            <circle cx="12" cy="12" r="8.5" />
            <path d="m8 12.5 2.5 2.5 5-5.5" />
        </>
    ),
    cross: (
        <>
            <circle cx="12" cy="12" r="8.5" />
            <path d="m9 9 6 6M15 9l-6 6" />
        </>
    ),
    db: (
        <>
            <ellipse cx="12" cy="6" rx="7" ry="3" />
            <path d="M5 6v12c0 1.7 3.1 3 7 3s7-1.3 7-3V6M5 12c0 1.7 3.1 3 7 3s7-1.3 7-3" />
        </>
    ),
    doc: (
        <>
            <path d="M6 3h8l4 4v14H6V3Z" />
            <path d="m9 14 2 2 4-4.5" />
        </>
    ),
    jsonrpc: (
        <path d="M9 4c-2 0-3 1-3 3v2c0 1.5-1 2.5-2 3 1 .5 2 1.5 2 3v2c0 2 1 3 3 3M15 4c2 0 3 1 3 3v2c0 1.5 1 2.5 2 3-1 .5-2 1.5-2 3v2c0 2-1 3-3 3" />
    ),
    graphql: (
        <path d="M12 7 6.5 16.5h11L12 7ZM12 3a2 2 0 1 0 0 4 2 2 0 0 0 0-4ZM5 16a2 2 0 1 0 0 4 2 2 0 0 0 0-4ZM19 16a2 2 0 1 0 0 4 2 2 0 0 0 0-4Z" />
    ),
    grpc: <path d="M4 9h14M14 5l4 4-4 4M20 15H6M10 11l-4 4 4 4" />,
};

export type IconName = keyof typeof SHAPES;

export function Icon({
    name,
    size = 24,
    color = 'currentColor',
}: {
    name: IconName;
    size?: number;
    color?: string;
}) {
    return (
        <svg
            aria-hidden="true"
            width={size}
            height={size}
            viewBox="0 0 24 24"
            fill="none"
            stroke={color}
            strokeWidth="1.5"
            strokeLinecap="round"
            strokeLinejoin="round"
        >
            {SHAPES[name]}
        </svg>
    );
}

/** The arrow between two tiles of a flow. */
export function Arrow() {
    return (
        <svg
            aria-hidden="true"
            width="28"
            height="12"
            viewBox="0 0 28 12"
            fill="none"
            stroke="var(--wire)"
            strokeWidth="1.5"
            strokeLinecap="round"
            strokeLinejoin="round"
        >
            <path d="M1 6h25M21.5 1.5 26 6l-4.5 4.5" />
        </svg>
    );
}
