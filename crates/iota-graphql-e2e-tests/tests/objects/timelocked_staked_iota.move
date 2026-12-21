// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//# init --protocol-version 13 --simulator --accounts C

//# run-graphql
{ # Initial query, before C creates a timelocked stake
  objects(filter: { type: "0x3::timelocked_staking::TimelockedStakedIota" }) {
    edges {
      cursor
      node {
        asMoveObject {
          asTimelockedStakedIota {
            principal
          }
        }
      }
    }
  }

  address(address: "@{C}") {
    timelockedStakedIotas {
      edges {
        cursor
        node {
          principal
        }
      }
    }
  }
}

//# programmable --sender C --inputs 10000000000 9999999999999 object(0x5) @validator_0
//> 0: SplitCoins(Gas, [Input(0)]);
//> 1: iota::coin::into_balance<iota::iota::IOTA>(Result(0));
//> 2: iota::timelock::lock<iota::balance::Balance<iota::iota::IOTA>>(Result(1), Input(1));
//> iota_system::timelocked_staking::request_add_stake(Input(2), Result(2), Input(3))

//# create-checkpoint

//# run-graphql
{ # The stake is pending until the epoch changes.
  address(address: "@{C}") {
    timelockedStakedIotas {
      edges {
        cursor
        node {
          stakeStatus
          estimatedReward
        }
      }
    }
  }
}

//# advance-epoch

//# create-checkpoint

//# run-graphql
{ # This query should pick up the recently Timelocked Staked IOTA.
  stakedIotaObjects: objects(filter: { type: "0x3::staking_pool::StakedIota" }) {
    edges {
      cursor
      node {
        asMoveObject {
          asTimelockedStakedIota {
            principal
          }
        }
      }
    }
  }

  objects(filter: { type: "0x3::timelocked_staking::TimelockedStakedIota" }) {
    edges {
      cursor
      node {
        asMoveObject {
          asStakedIota {
            principal
          }
          asTimelockedStakedIota {
            principal
            poolId
            expirationTimestamp
            label
          }
        }
      }
    }
  }

  address(address: "@{C}") {
    timelockedStakedIotas {
      edges {
        cursor
        node {
          principal
          poolId
          requestedEpoch {
            epochId
          }
          activatedEpoch {
            epochId
          }
          stakeStatus
          estimatedReward
          expirationTimestamp
          label
        }
      }
    }
  }
}

//# advance-epoch

//# create-checkpoint

//# run-graphql
{ # One epoch after the stake became active.
  address(address: "@{C}") {
    timelockedStakedIotas {
      edges {
        cursor
        node {
          stakeStatus
          estimatedReward
        }
      }
    }
  }
}
