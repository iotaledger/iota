// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2026 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

//# init --protocol-version 13 --simulator --accounts C

//# run-graphql
{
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

//# advance-epoch

//# programmable --sender C --inputs 20000000000 9999999999999 object(0x5) @validator_0
//> 0: SplitCoins(Gas, [Input(0)]);
//> 1: iota::coin::into_balance<iota::iota::IOTA>(Result(0));
//> 2: iota::timelock::lock<iota::balance::Balance<iota::iota::IOTA>>(Result(1), Input(1));
//> iota_system::timelocked_staking::request_add_stake(Input(2), Result(2), Input(3))

//# create-checkpoint

//# advance-epoch

//# view-object 2,1

//# view-object 5,0

//# run-graphql
{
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

//# run-graphql --cursors bcs(@{obj_2_1},2,1) bcs(@{obj_5_0},4,1)
# Even though there is a stake created after the initial one, the cursor locks the upper bound to
# checkpoint 1 - at that point in time, we did not have any additional stakes.
{
  after_obj_2_1_chkpt_1: address(address: "@{C}") {
    timelockedStakedIotas(after: "@{cursor_0}") {
      edges {
        cursor
        node {
          principal
        }
      }
    }
  }
  before_obj_2_1_chkpt_1: address(address: "@{C}") {
    timelockedStakedIotas(before: "@{cursor_0}") {
      edges {
        cursor
        node {
          principal
        }
      }
    }
  }
  after_obj_5_0_chkpt_1: address(address: "@{C}") {
    timelockedStakedIotas(after: "@{cursor_1}") {
      edges {
        cursor
        node {
          principal
        }
      }
    }
  }
  before_obj_5_0_chkpt_1: address(address: "@{C}") {
    timelockedStakedIotas(before: "@{cursor_1}") {
      edges {
        cursor
        node {
          principal
        }
      }
    }
  }
}

//# run-graphql --cursors bcs(@{obj_2_1},2,3) bcs(@{obj_5_0},4,3)
# The second stake was created at checkpoint 3, and thus will be visible.
{
  after_obj_2_1_chkpt_3: address(address: "@{C}") {
    timelockedStakedIotas(after: "@{cursor_0}") {
      edges {
        cursor
        node {
          principal
        }
      }
    }
  }
  before_obj_2_1_chkpt_3: address(address: "@{C}") {
    timelockedStakedIotas(before: "@{cursor_0}") {
      edges {
        cursor
        node {
          principal
        }
      }
    }
  }
  after_obj_5_0_chkpt_3: address(address: "@{C}") {
    timelockedStakedIotas(after: "@{cursor_1}") {
      edges {
        cursor
        node {
          principal
        }
      }
    }
  }
  before_obj_5_0_chkpt_3: address(address: "@{C}") {
    timelockedStakedIotas(before: "@{cursor_1}") {
      edges {
        cursor
        node {
          principal
        }
      }
    }
  }
}
