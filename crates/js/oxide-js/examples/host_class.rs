//! Exposing a Rust struct to JavaScript as a class.
//!
//! ```sh
//! cargo run -p oxide-js --example host_class
//! ```

use oxide_js::{Class, Context, JsError, Object, Runtime};

/// A bank account implemented in Rust.
struct Account {
    owner: String,
    balance: i64,
}

fn main() -> Result<(), JsError> {
    let mut rt = Runtime::new();

    let class = Class::<Account>::builder("Account")
        .length(1)
        // `new Account(owner)` from JavaScript.
        .constructor(|cx| {
            Ok(Account {
                owner: cx.arg(0)?,
                balance: 0,
            })
        })
        .method("deposit", |cx, acct| {
            let amount: i64 = cx.arg(0)?;
            if amount <= 0 {
                return Err(JsError::range_error("deposit must be positive"));
            }
            acct.balance += amount;
            Ok(acct.balance)
        })
        .method("withdraw", |cx, acct| {
            let amount: i64 = cx.arg(0)?;
            if amount > acct.balance {
                let msg = format!("{} has only {}", acct.owner, acct.balance);
                return Err(JsError::new("InsufficientFunds", msg));
            }
            acct.balance -= amount;
            Ok(acct.balance)
        })
        .getter("balance", |_cx, acct| Ok(acct.balance))
        .getter("owner", |_cx, acct| Ok(acct.owner.clone()))
        .setter("owner", |cx, acct, v| {
            acct.owner = cx.to_rust(v)?;
            Ok(())
        })
        .build(&mut rt)?;
    rt.set_global("Account", class.constructor())?;

    // An instance created from Rust, visible to scripts.
    let bank = class.instance(
        &mut rt,
        Account {
            owner: "bank".into(),
            balance: 1_000,
        },
    );
    rt.set_global("bank", &bank)?;

    rt.eval(
        r#"
        const alice = new Account("alice");
        alice.deposit(100);
        alice.withdraw(30);
        print(`${alice.owner}: ${alice.balance}`);
        try { alice.withdraw(1000) } catch (e) { print(`${e.name}: ${e.message}`) }
        // JavaScript subclasses work too.
        class Savings extends Account {
            addInterest(rate) { return this.deposit(Math.round(this.balance * rate)) }
        }
        const s = new Savings("bob");
        s.deposit(200);
        print(`bob after interest: ${s.addInterest(0.05)}`);
        bank.withdraw(250);
        "#,
    )?;
    for line in rt.take_printed() {
        println!("{line}");
    }

    // The Rust side sees changes made by scripts.
    let data = bank.host_data::<Account>(&mut rt).expect("an Account");
    println!("bank balance seen from Rust: {}", data.borrow().balance);

    let alice: Object = rt.eval_as("alice")?;
    let acct = alice.host_data::<Account>(&mut rt).expect("an Account");
    println!("alice balance seen from Rust: {}", acct.borrow().balance);
    Ok(())
}
