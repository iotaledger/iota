// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

const tsSDK = require('./ts-sdk');
const iotaSDK = require('./iota-sdk');
const notarization = require("./notarization");
const hierarchies = require('./hierarchies');
const identity = require('./identity');

import frameworkCategoryLink from '../developer/references/framework/iota/_category_.json';
import systemCategoryLink from '../developer/references/framework/iota_system/_category_.json';
import stdlibCategoryLink from '../developer/references/framework/std/_category_.json';
import stardustCategoryLink from '../developer/references/framework/stardust/_category_.json';

import testnetFrameworkCategoryLink from '../developer/references/framework/testnet/iota/_category_.json';
import testnetSystemCategoryLink from '../developer/references/framework/testnet/iota_system/_category_.json';
import testnetStdlibCategoryLink from '../developer/references/framework/testnet/std/_category_.json';
import testnetStardustCategoryLink from '../developer/references/framework/testnet/stardust/_category_.json';

import devnetFrameworkCategoryLink from '../developer/references/framework/devnet/iota/_category_.json';
import devnetSystemCategoryLink from '../developer/references/framework/devnet/iota_system/_category_.json';
import devnetStdlibCategoryLink from '../developer/references/framework/devnet/std/_category_.json';
import devnetStardustCategoryLink from '../developer/references/framework/devnet/stardust/_category_.json';

const developer = [
    'developer/developer',
    'developer/network-overview',
    {
        type: 'category',
        label: 'Getting Started',
        collapsed: true,
        link: {
            type: 'doc',
            id: 'developer/getting-started/getting-started',
        },
        items: [
            'developer/getting-started/iota-environment',
            'developer/getting-started/install-iota',
            'developer/getting-started/connect',
            'developer/getting-started/local-network',
            'developer/getting-started/get-address',
            'developer/getting-started/get-coins',
            'developer/getting-started/create-a-package',
            'developer/getting-started/create-a-module',
            'developer/getting-started/build-test',
            'developer/getting-started/publish',
            'developer/getting-started/debug',
            'developer/getting-started/client-tssdk',
            'developer/getting-started/oracles',
            'developer/getting-started/move-trace-debug',
            'developer/getting-started/install-move-extension',
        ],
    },
    {
        type: 'category',
        label: 'Explanations',
        items: [
            {
                type: 'category',
                label: 'Cryptography',
                link: {
                    type: 'doc',
                    id: 'developer/cryptography',
                },
                items: [
                    {
                        type: 'category',
                        label: 'Transaction Authentication',
                        link: {
                            type: 'doc',
                            id: 'developer/cryptography/transaction-auth',
                        },
                        items: [
                            'developer/cryptography/transaction-auth/keys-addresses',
                            'developer/cryptography/transaction-auth/signatures',
                            'developer/cryptography/transaction-auth/multisig',
                            'developer/cryptography/transaction-auth/intent-signing',
                        ],
                    },
                    'developer/cryptography/checkpoint-verification',
                    {
                        type: 'category',
                        label: 'Smart Contract Cryptography',
                        link: {
                            type: 'doc',
                            id: 'developer/cryptography/on-chain',
                        },
                        items: [
                            'developer/cryptography/on-chain/signing',
                            'developer/cryptography/on-chain/groth16',
                            'developer/cryptography/on-chain/hashing',
                            'developer/cryptography/on-chain/ecvrf',
                        ],
                    },
                ],
            },
        ]
    },
    {
        type: 'category',
        label: 'How To',
        items: [
            {
                type: 'category',
                label: 'Transactions',
                link: {
                    type: 'doc',
                    id: 'developer/iota-101/transactions/transactions',
                },
                items: [
                    'developer/iota-101/transactions/sign-and-send-transactions',
                    {
                        type: 'category',
                        label: 'Sponsored Transactions',
                        link: {
                            type: 'doc',
                            id: 'developer/iota-101/transactions/sponsored-transactions/about-sponsored-transactions',
                        },
                        items: [
                            'developer/iota-101/transactions/sponsored-transactions/about-sponsored-transactions',
                            'developer/iota-101/transactions/sponsored-transactions/use-sponsored-transactions',
                        ],
                    },
                    {
                        type: 'category',
                        label: 'Working with PTBs',
                        link: {
                            type: 'doc',
                            id: 'developer/iota-101/transactions/ptb/programmable-transaction-blocks-overview',
                        },
                        items: [
                            'developer/iota-101/transactions/ptb/programmable-transaction-blocks',
                            'developer/iota-101/transactions/ptb/building-programmable-transaction-blocks-ts-sdk',
                            'developer/iota-101/transactions/ptb/simulating-references',
                            'developer/iota-101/transactions/ptb/coin-management',
                            'developer/iota-101/transactions/ptb/optimizing-gas-with-coin-merging',
                        ],
                    },
                ],
            },
            'developer/exchange-integration',
            'developer/advanced/custom-indexer',
        ]
    },
    {
        type: 'category',
        label: 'Tutorials',
        items: [
            'developer/tutorials/simple-token-transfer',
            'developer/tutorials/coffee-example',
            {
                type: 'category',
                label: 'Sponsored Transactions',
                items: [
                    'developer/tutorials/sponsored-transactions/sponsored-txs',
                    'developer/tutorials/sponsored-transactions/media-platform-package',
                    'developer/tutorials/sponsored-transactions/production-gas-station',
                    {
                        type: 'category',
                        label: 'Custom Implementation',
                        items: [
                            'developer/tutorials/sponsored-transactions/gas-station-server',
                            'developer/tutorials/sponsored-transactions/transaction-builder',
                        ],
                    },
                ],
            },
            {
                type: 'category',
                label: "Independent Ticketing System Tutorial",
                items: [
                    'developer/tutorials/independent-ticketing-system/package',
                    'developer/tutorials/independent-ticketing-system/frontend',
                ]
            },
            'developer/tutorials/live-concert',
            'developer/tutorials/retail-store',
            'developer/tutorials/validate-university-degree',
            'developer/tutorials/create-review-rating-dao-with-multisig',
            {
                type: 'category',
                label: 'Account Abstraction',
                items: [
                    'developer/tutorials/account-abstraction/basic-authentication-flow',
                    'developer/tutorials/account-abstraction/create-and-use-a-smart-account',
                    'developer/tutorials/account-abstraction/smart-account-typescript',
                ],
            },
            {
                type: 'category',
                label: 'Workshops',
                link: {
                    type: 'doc',
                    id: 'developer/workshops/index',
                },
                items: [
                    {
                        type: 'doc',
                        id: 'developer/workshops/core/I-introduction-to-smart-contracts',
                        label: 'Core I: Init and Deploy a Grants package',
                    },
                    {
                        type: 'doc',
                        id: 'developer/workshops/core/II-shared-objects-dynamic-fields-ptbs',
                        label: 'Core II: Coordination with Shared Objects, Dynamic Fields, and PTBs',
                    },
                    {
                        type: 'doc',
                        id: 'developer/workshops/core/III-capabilities-state-tests',
                        label: 'Core III: Capabilities, Type-State, Abilities & Tests',
                    },
                    {
                        type: 'doc',
                        id: 'developer/workshops/core/IV-capstone-dapp-kit',
                        label: 'Core IV: Wrapping it up - Dapp',
                    },
                    {
                        type: 'doc',
                        id: 'developer/workshops/minting-and-managing-tokens',
                        label: 'Minting and Managing Tokens',
                    },
                    {
                        type: 'doc',
                        id: 'developer/workshops/iota-notarization-truedoc',
                        label: 'IOTA Notarization Workshop',
                    },
                    {
                        type: 'doc',
                        id: 'developer/workshops/identity-workshop',
                        label: 'IOTA Identity Workshop',
                    },
                    {
                        type: 'doc',
                        id: 'developer/workshops/gas-station-workshop',
                        label: 'IOTA Gas Station Workshop',
                    },
                    {
                        type: 'doc',
                        id: 'developer/workshops/building-decentralized-applications-with-dapp-kit',
                        label: 'Building Decentralized Applications with dapp-kit Workshop',
                    },
                    {
                        type: 'doc',
                        id: 'developer/workshops/hierarchy-workshop',
                        label: 'IOTA Hierarchy Workshop',
                    },
                ],
            },
        ],
    },
    {
        type: 'category',
        label: 'References',
        items: [
            {
                type: 'doc',
                id: 'developer/references/references',
                label: 'Overview',
            },
            {
                type: 'category',
                label: 'IOTA RPC',
                link: {
                    type: 'doc',
                    id: 'developer/references/iota-api',
                },
                items: [
                    {
                        type: 'link',
                        label: 'GraphQL',
                        href: '/developer/references/iota-graphql',
                        description: 'IOTA GraphQL API Reference',
                    },
                    {
                        type: 'link',
                        label: 'JSON-RPC',
                        href: '/iota-api-ref',
                        description: 'IOTA JSON-RPC API Reference',
                    },
                    'developer/references/iota-api/rpc-best-practices',
                ],
            },
            {
                type: 'link',
                label: 'Third-Party Blockberry API',
                href: 'https://docs.blockberry.one/reference/iota-testnet-quickstart',
                description: 'Third-Party Blockberry API Reference',
            },
            {
                type: 'category',
                label: 'Execution Architecture',
                link: {
                    type: 'doc',
                    id: 'developer/references/execution-architecture/execution-layer',
                },
                items: [
                    'developer/references/execution-architecture/iota-execution',
                    'developer/references/execution-architecture/adapter',
                    'developer/references/execution-architecture/natives',
                ],
            },
            'developer/references/research-papers',
            'developer/references/iota-glossary',
            {
                type: 'category',
                label: 'Contribute',
                link: {
                    type: 'doc',
                    id: 'developer/references/contribute/contribution-process',
                },
                items: [
                    'developer/references/contribute/contribution-process',
                    'developer/references/contribute/code-of-conduct',
                    'developer/references/contribute/contribute-to-iota-repos',
                    'developer/advanced/iota-repository',
                    'developer/references/contribute/style-guide',
                    'developer/references/contribute/import-code-docs',
                ],
            },
        ],
    },
    {
        type: 'html',
        value: '<hr/>',
    },
    {
        type: 'category',
        label: 'Move',
        items: [
            {
                type: 'category',
                label: 'Explanations',
                items: [
                    {
                        type: 'category',
                        label: 'Object Model',
                        items: [
                            'developer/iota-101/objects/object-model',
                            'developer/iota-101/objects/shared-owned',
                            'developer/iota-101/objects/shared-object-example',
                            {
                                type: 'category',
                                label: 'Object Ownership',
                                link: {
                                    type: 'doc',
                                    id: 'developer/iota-101/objects/object-ownership/object-ownership',
                                },
                                items: [
                                    'developer/iota-101/objects/object-ownership/address-owned',
                                    'developer/iota-101/objects/object-ownership/immutable',
                                    'developer/iota-101/objects/object-ownership/shared',
                                    'developer/iota-101/objects/object-ownership/wrapped',
                                ],
                            },
                            'developer/iota-101/objects/uid-id',
                            {
                                type: 'category',
                                label: 'Dynamic Fields',
                                link: {
                                    type: 'doc',
                                    id: 'developer/iota-101/objects/dynamic-fields/dynamic-fields',
                                },
                                items: ['developer/iota-101/objects/dynamic-fields/tables-bags'],
                            },
                            {
                                type: 'category',
                                label: 'Transfers',
                                link: {
                                    type: 'doc',
                                    id: 'developer/iota-101/objects/transfers/transfers',
                                },
                                items: [
                                    'developer/iota-101/objects/transfers/custom-rules',
                                    'developer/iota-101/objects/transfers/transfer-to-object',
                                ],
                            },
                            'developer/iota-101/objects/events',
                            'developer/iota-101/objects/versioning',
                        ],
                    },
                    {
                        type: 'category',
                        label: 'Move Overview',
                        items: [
                            'developer/iota-101/move-overview/move-overview',
                            'developer/iota-101/move-overview/strings',
                            'developer/iota-101/move-overview/collections',
                            'developer/iota-101/move-overview/init',
                            'developer/iota-101/move-overview/visibility',
                            'developer/iota-101/move-overview/entry-functions',
                            'developer/iota-101/using-events',
                            'developer/iota-101/access-time',
                            {
                                type: 'category',
                                label: 'Structs and Abilities',
                                items: [
                                    'developer/iota-101/move-overview/structs-and-abilities/struct',
                                    'developer/iota-101/move-overview/structs-and-abilities/copy',
                                    'developer/iota-101/move-overview/structs-and-abilities/drop',
                                    'developer/iota-101/move-overview/structs-and-abilities/key',
                                    'developer/iota-101/move-overview/structs-and-abilities/store',
                                ],
                            },
                            'developer/iota-101/move-overview/one-time-witness',
                            {
                                type: 'category',
                                label: 'Package Upgrades',
                                items: [
                                    'developer/iota-101/move-overview/package-upgrades/introduction',
                                    'developer/iota-101/move-overview/package-upgrades/upgrade',
                                    'developer/iota-101/move-overview/package-upgrades/automated-address-management',
                                    'developer/iota-101/move-overview/package-upgrades/custom-policies',
                                ],
                            },
                            'developer/iota-101/move-overview/ownership-scope',
                            'developer/iota-101/move-overview/references',
                            'developer/iota-101/move-overview/generics',
                            {
                                type: 'category',
                                label: 'Patterns',
                                items: [
                                    'developer/iota-101/move-overview/patterns/patterns',
                                    'developer/iota-101/move-overview/patterns/capabilities',
                                    'developer/iota-101/move-overview/patterns/witness',
                                    'developer/iota-101/move-overview/patterns/transferable-witness',
                                    'developer/iota-101/move-overview/patterns/hot-potato',
                                    'developer/iota-101/move-overview/patterns/id-pointer',
                                ],
                            },
                            'developer/iota-101/move-overview/conventions',
                        ],
                    },
                    {
                        type: 'category',
                        label: 'View Functions',
                        items: [
                            'developer/move/explanations/view-functions',
                        ]
                    }
                ],
            },
            {
                type: 'category',
                label: 'How To',
                items: [
                    {
                        type: 'category',
                        label: 'Create Coins and Tokens',
                        link: {
                            type: 'doc',
                            id: 'developer/iota-101/create-coin/create-coin',
                        },
                        items: [
                            'developer/iota-101/create-coin/regulated',
                            'developer/iota-101/create-coin/migrate-to-coin-manager',
                            'developer/iota-101/create-coin/in-game-token',
                            'developer/iota-101/create-coin/loyalty',
                        ],
                    },
                    {
                        type: 'category',
                        label: 'NFT',
                        items: ['developer/iota-101/nft/create-nft', 'developer/iota-101/nft/rent-nft', 'developer/iota-101/nft/marketplace'],
                    },
                    {
                        type: 'category',
                        label: 'View Functions',
                        items: [
                            'developer/move/how-tos/define-a-view-function', 
                            'developer/move/how-tos/call-a-view-function'
                        ],
                    }
                ],
            },
            {
                type: 'category',
                label: 'References',
                items: [
                    {
                        type: 'category',
                        label: 'Framework',
                        link: {
                            type: 'doc',
                            id: 'developer/references/iota-move',
                        },
                        items: [
                            {
                                type: 'category',
                                label: 'Framework Mainnet',
                                link: {
                                    type: 'doc',
                                    id: 'developer/references/framework',
                                },
                                items: [
                                    { type: 'category', label: 'IOTA Framework', link: frameworkCategoryLink.link, items: [{ type: 'autogenerated', dirName: 'developer/references/framework/iota' }] },
                                    { type: 'category', label: 'IOTA System', link: systemCategoryLink.link, items: [{ type: 'autogenerated', dirName: 'developer/references/framework/iota_system' }] },
                                    { type: 'category', label: 'Move Stdlib', link: stdlibCategoryLink.link, items: [{ type: 'autogenerated', dirName: 'developer/references/framework/std' }] },
                                    { type: 'category', label: 'Stardust', link: stardustCategoryLink.link, items: [{ type: 'autogenerated', dirName: 'developer/references/framework/stardust' }] },
                                ],
                            },
                            {
                                type: 'category',
                                label: 'Framework Testnet',
                                items: [
                                    { type: 'category', label: 'IOTA Framework', link: testnetFrameworkCategoryLink.link, items: [{ type: 'autogenerated', dirName: 'developer/references/framework/testnet/iota' }] },
                                    { type: 'category', label: 'IOTA System', link: testnetSystemCategoryLink.link, items: [{ type: 'autogenerated', dirName: 'developer/references/framework/testnet/iota_system' }] },
                                    { type: 'category', label: 'Move Stdlib', link: testnetStdlibCategoryLink.link, items: [{ type: 'autogenerated', dirName: 'developer/references/framework/testnet/std' }] },
                                    { type: 'category', label: 'Stardust', link: testnetStardustCategoryLink.link, items: [{ type: 'autogenerated', dirName: 'developer/references/framework/testnet/stardust' }] },
                                ],
                            },
                            {
                                type: 'category',
                                label: 'Framework Devnet',
                                items: [
                                    { type: 'category', label: 'IOTA Framework', link: devnetFrameworkCategoryLink.link, items: [{ type: 'autogenerated', dirName: 'developer/references/framework/devnet/iota' }] },
                                    { type: 'category', label: 'IOTA System', link: devnetSystemCategoryLink.link, items: [{ type: 'autogenerated', dirName: 'developer/references/framework/devnet/iota_system' }] },
                                    { type: 'category', label: 'Move Stdlib', link: devnetStdlibCategoryLink.link, items: [{ type: 'autogenerated', dirName: 'developer/references/framework/devnet/std' }] },
                                    { type: 'category', label: 'Stardust', link: devnetStardustCategoryLink.link, items: [{ type: 'autogenerated', dirName: 'developer/references/framework/devnet/stardust' }] },
                                ],
                            },
                        ],
                    },
                    {
                        type: 'category',
                        label: 'Move Language',
                        items: [
                            'developer/references/move/move-toml',
                            'developer/references/move/move-lock',
                            'developer/references/move/abilities',
                            'developer/references/move/generics',
                            'developer/references/move/view-functions',
                            {
                                type: 'link',
                                label: 'Move Language (GitHub)',
                                href: 'https://github.com/move-language/move/blob/main/language/documentation/book/src/introduction.md',
                            },
                        ]
                    }
                ],
            },
            {
                type: 'category',
                label: 'Standards',
                link: {
                    type: 'generated-index',
                    title: 'IOTA Standards Overview',
                    description:
                        'Standards on the IOTA blockchain are features, frameworks, or apps that you can extend or customize.',
                    slug: 'developer/standards',
                },
                items: [
                    'developer/standards/coin',
                    'developer/standards/coin-manager',
                    {
                        type: 'category',
                        label: 'Closed-Loop Token',
                        link: {
                            type: 'doc',
                            id: 'developer/standards/closed-loop-token',
                        },
                        items: [
                            'developer/standards/closed-loop-token/action-request',
                            'developer/standards/closed-loop-token/token-policy',
                            'developer/standards/closed-loop-token/spending',
                            'developer/standards/closed-loop-token/rules',
                            'developer/standards/closed-loop-token/coin-token-comparison',
                            'developer/standards/closed-loop-token/tutorial',
                        ],
                    },
                    'developer/standards/kiosk',
                    'developer/standards/kiosk-apps',
                    'developer/standards/display',
                    'developer/standards/wallet-standard',
                ],
            },
            'developer/advanced/introducing-move-2024',
            'developer/advanced/onchain-randomness',
            'developer/advanced/asset-tokenization',
            {
                type: 'category',
                label: 'Challenges',
                link: {
                    type: 'doc',
                    id: 'developer/iota-move-ctf/introduction',
                },
                items: [
                    'developer/iota-move-ctf/challenge_0',
                    'developer/iota-move-ctf/challenge_1',
                    'developer/iota-move-ctf/challenge_2',
                    'developer/iota-move-ctf/challenge_3',
                    'developer/iota-move-ctf/challenge_4',
                    'developer/iota-move-ctf/challenge_5',
                    'developer/iota-move-ctf/challenge_6',
                    'developer/iota-move-ctf/challenge_7',
                    'developer/iota-move-ctf/challenge_8',
                ],
            },
            {
                type: 'category',
                label: 'From Solidity/EVM to Move',
                collapsed: true,
                link: {
                    type: 'doc',
                    id: 'developer/evm-to-move/evm-to-move',
                },
                items: [
                    'developer/evm-to-move/tooling-apis',
                    'developer/evm-to-move/creating-token',
                    'developer/evm-to-move/creating-nft',
                ],
            },
        ],
    },
    {
        type: 'category',
        label: 'Account Abstraction',
        link: {
            type: 'doc',
            id: 'developer/account-abstraction/account-abstraction',
        },
        items: [
            {
                type: 'category',
                label: 'Explanations',
                items: [
                    'developer/account-abstraction/explanations/introduction',
                    'developer/account-abstraction/explanations/components',
                    'developer/account-abstraction/explanations/design-principles',
                    {
                        type: 'category',
                        label: 'SmartAccount',
                        items: [
                            'developer/account-abstraction/explanations/smart-account/overview',
                            'developer/account-abstraction/explanations/smart-account/key-proof',
                            'developer/account-abstraction/explanations/smart-account/claim-account',
                        ],
                    },
                ],
            },
            {
                type: 'category',
                label: 'How To',
                link: {
                    type: 'generated-index',
                    slug: 'developer/account-abstraction/how-tos',
                },
                items: [
                    {
                        type: 'category',
                        label: 'Account Creation and Management',
                        link: {
                            type: 'generated-index',
                            slug: 'developer/account-abstraction/how-tos/create-manage',
                        },
                        description: 'How to create and manage accounts.',
                        items: [
                            'developer/account-abstraction/how-tos/create-manage/create-iotaccount',
                            'developer/account-abstraction/how-tos/create-manage/manage-iotaccount-fields',
                            'developer/account-abstraction/how-tos/create-manage/rotate-iotaccount-properties',
                        ]
                    },
                    {
                        type: 'category',
                        label: 'Authenticator',
                        link: {
                            type: 'generated-index',
                            slug: 'developer/account-abstraction/how-tos/authenticator',
                        },
                        description: 'How to create and manage authenticators for accounts.',
                        items: [
                            'developer/account-abstraction/how-tos/authenticator/basic',
                            'developer/account-abstraction/how-tos/authenticator/create-public-key-authentication',
                            'developer/account-abstraction/how-tos/authenticator/function-call-keys',
                            'developer/account-abstraction/how-tos/authenticator/create-time-locked-account',
                            'developer/account-abstraction/how-tos/authenticator/create-onesig-account',
                            'developer/account-abstraction/how-tos/authenticator/create-spending-limit-account',
                            'developer/account-abstraction/how-tos/authenticator/create-whitelist-sponsorship-account',
                            'developer/account-abstraction/how-tos/authenticator/create-lean-imt-account',
                            'developer/account-abstraction/how-tos/authenticator/dynamic-multisig-account',
                        ]
                    },
                    {
                        type: 'category',
                        label: 'SmartAccount',
                        link: {
                            type: 'generated-index',
                            slug: 'developer/account-abstraction/how-tos/smart-account',
                        },
                        description: 'How to create, use and find SmartAccounts, the account type of the IOTA framework.',
                        items: [
                            'developer/account-abstraction/how-tos/smart-account/create-smart-account',
                            'developer/account-abstraction/how-tos/smart-account/send-transaction',
                            'developer/account-abstraction/how-tos/smart-account/rotate-public-key',
                            'developer/account-abstraction/how-tos/smart-account/switch-authenticator',
                            'developer/account-abstraction/how-tos/smart-account/claim-address',
                            'developer/account-abstraction/how-tos/smart-account/find-accounts-by-key',
                            'developer/account-abstraction/how-tos/smart-account/read-smart-account',
                            'developer/account-abstraction/how-tos/smart-account/set-gas-budget',
                        ],
                    },
                    {
                        type: 'category',
                        label: 'Authentication Security Best Practices',
                        link: {
                            type: 'generated-index',
                            slug: 'developer/account-abstraction/how-tos/security',
                        },
                        description: 'How to secure abstract accounts.',
                        items: [
                            'developer/account-abstraction/how-tos/security/inputs-cryptographic-protection',
                            'developer/account-abstraction/how-tos/security/tx-data-cryptographic-protection',
                            'developer/account-abstraction/how-tos/security/sender-identity-binding',
                            'developer/account-abstraction/how-tos/security/shared-object-inputs',
                        ],
                    },
                ],
            },
            {
                type: 'category',
                label: 'References',
                items: [
                    'developer/account-abstraction/references/smart-account',
                ],
            },
        ],
    },
    {
        type: 'category',
        label: 'TS SDK',
        items: tsSDK,
    },
    {
        type: 'category',
        label: 'IOTA SDK',
        items: iotaSDK,
    },
    {
        type: 'category',
        label: 'GraphQL',
        items: [
            {
                type: 'category',
                label: 'How To',
                items: [
                    'developer/getting-started/graphql-rpc',
                    'developer/graphql-rpc',
                    'developer/advanced/graphql-migration',
                ],
            },
            {
                type: 'category',
                label: 'References',
                items: [
                    {
                        type: 'category',
                        label: 'GraphQL',
                        link: {
                            type: 'doc',
                            id: 'developer/references/iota-graphql',
                        },
                        items: [
                            {
                                type: 'autogenerated',
                                dirName: 'developer/references/iota-api/iota-graphql/reference',
                            },
                        ],
                    },
                ],
            },
        ],
    },
    {
        type: 'category',
        label: 'CLI',
        items: [
            {
                type: 'category',
                label: 'IOTA CLI',
                link: {
                    type: 'doc',
                    id: 'developer/references/cli',
                },
                items: [
                    'developer/references/cli/client',
                    'developer/references/cli/ptb',
                    'developer/references/cli/keytool',
                    'developer/references/cli/move',
                    'developer/references/cli/validator',
                    'developer/references/cli/cheatsheet',
                ],
            },
            'developer/references/cli/localnet',
            {
                type: 'category',
                label: 'IOTA Tool CLI',
                link: {
                    type: 'doc',
                    id: 'developer/references/cli/iota-tool',
                },
                items: [
                    'developer/references/cli/ceremony',
                ],
            },
        ],
    },
    {
        type: 'category',
        label: 'IOTA Trust Framework',
        link: {
            type: 'doc',
            id: 'developer/iota-trust-framework',
        },
        items: [
            {
                type: 'category',
                label: 'Identity',
                collapsed: true,
                items: identity,
            },
            {
                type: 'category',
                label: 'Notarization',
                items: notarization,
            },
            {
                type: 'category',
                label: 'Hierarchies',
                items: hierarchies,
            },
        ],
    },
    {
        type: 'html',
        value: '<hr/>',
    },
    {
        type: 'category',
        label: 'Migrating from IOTA Stardust',
        link: {
            type: 'doc',
            id: 'developer/stardust/stardust-migration',
        },
        items: [
            'developer/stardust/exchanges',
            'developer/stardust/move-models',
            'developer/stardust/addresses',
            'developer/stardust/units',
            'developer/stardust/migration-process',
            {
                type: 'category',
                label: 'Claiming Stardust Assets',
                link: {
                    type: 'doc',
                    id: 'developer/stardust/claiming',
                },
                items: [
                    {
                        type: 'doc',
                        label: 'Basic Outputs',
                        id: 'developer/stardust/claiming/basic',
                    },
                    {
                        type: 'doc',
                        label: 'Nft Outputs',
                        id: 'developer/stardust/claiming/nft',
                    },
                    {
                        type: 'doc',
                        label: 'Alias Outputs',
                        id: 'developer/stardust/claiming/alias',
                    },
                    {
                        type: 'doc',
                        label: 'Foundry Outputs',
                        id: 'developer/stardust/claiming/foundry',
                    },
                    {
                        type: 'doc',
                        label: 'Output unlockable by an Alias/Nft Address',
                        id: 'developer/stardust/claiming/address-unlock-condition',
                    },
                    {
                        type: 'doc',
                        label: 'Self-sponsor IOTA Claiming',
                        id: 'developer/stardust/claiming/self-sponsor',
                    },
                ],
            },
        ],
    },
    'developer/dev-cheat-sheet',
];
module.exports = developer;
