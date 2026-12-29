//! Some lines of `test/ka-table.inc` of libxcrypt, which come from the independent implementations of passlib.
//! Password and hash.

pub const KNOWN_ANSWERS: &[(&str, &str)] = &[
    (
        "",
        "$y$j75$.......$/FQush7wojITE6a6KwAF4pUyKZAyYRCYJdWcgqjTeS7",
    ),
    (
        "Hello world!",
        "$y$j75$LdJMENpBABJJ3hIHjB1Bi.$7jWcEoQKhxMUMQ0E.6waDjn7XDoqraSK3MjNTjRQ6R4",
    ),
    (
        "supercalifragilisticexpialidocious",
        "$y$j85$.......$JptZ9stAo2Kd16dZwa7WKierQpfoToBFOeBlGigcxV7",
    ),
    (
        "",
        "$gy$j75$.......$C5BUyYB5xps0ocKn7vbPXrA/CKww4ZbrgU3O.X0kiy8",
    ),
    (
        "Hello world!",
        "$gy$j75$LdJMENpBABJJ3hIHjB1Bi.$5jeCDa.gqje1rkEFrCfYWc0atZtZSqocZrak0uAbf18",
    ),
    (
        "supercalifragilisticexpialidocious",
        "$gy$j85$.......$0FudcGnwMUXxgo6FhxYmJGbeP8SnOonK5A8hfxhMxM7",
    ),
    (
        "",
        "$sm3y$j75$.......$jLlybI3.a4oUf75jlH1cAu3iZ25uTH7pMKjmVkEoO53",
    ),
    (
        "Hello world!",
        "$sm3y$j75$LdJMENpBABJJ3hIHjB1Bi.$T5oJ8L.jiL/FeyTFmiU8pkr.Eyetg6OyCSCi0EroP.6",
    ),
    (
        "supercalifragilisticexpialidocious",
        "$sm3y$j85$.......$3mACU.qVO2c1S7ibVvBzCUnM/tod6xFQuzPP8zlLNQ8",
    ),
    (
        "",
        "$7$66..../....SodiumChloride$SpJsFY2pIFcsdECgiLhE7VnInSJAT3kTfdlS6S6xFq9",
    ),
    (
        "Hello world!",
        "$7$66..../....unUNunUNunUNun$s3CcnrhMQ1QUz621AevEZCTXCd57u5RHmmoGiBQvQ39",
    ),
    (
        "supercalifragilisticexpialidocious",
        "$7$76..../....SodiumChloride$ZSsEFxX0KbK1vjSTJyHoEF2Y2wxeXcDYk6.cZFz0SM.",
    ),
    (
        "",
        "$2b$05$CCCCCCCCCCCCCCCCCCCCC.7uG0VCzI2bS7j6ymqJi9CdcdxiRTWNy",
    ),
    (
        "Hello world!",
        "$2b$05$abcdefghijklmnopqrstuu7nFISH/8YdwlXD3lw69A4iBUf6fvWAW",
    ),
    (
        "supercalifragilisticexpialidocious",
        "$2b$04$CCCCCCCCCCCCCCCCCCCCC.mqD8IRcEmTxZ.ChOQZyLHygiTWmqvk2",
    ),
    (
        "",
        "$2y$05$CCCCCCCCCCCCCCCCCCCCC.7uG0VCzI2bS7j6ymqJi9CdcdxiRTWNy",
    ),
    (
        "Hello world!",
        "$2y$05$abcdefghijklmnopqrstuu7nFISH/8YdwlXD3lw69A4iBUf6fvWAW",
    ),
    (
        "supercalifragilisticexpialidocious",
        "$2y$04$CCCCCCCCCCCCCCCCCCCCC.mqD8IRcEmTxZ.ChOQZyLHygiTWmqvk2",
    ),
    (
        "",
        "$2a$05$CCCCCCCCCCCCCCCCCCCCC.7uG0VCzI2bS7j6ymqJi9CdcdxiRTWNy",
    ),
    (
        "Hello world!",
        "$2a$05$abcdefghijklmnopqrstuu7nFISH/8YdwlXD3lw69A4iBUf6fvWAW",
    ),
    (
        "supercalifragilisticexpialidocious",
        "$2a$04$CCCCCCCCCCCCCCCCCCCCC.mqD8IRcEmTxZ.ChOQZyLHygiTWmqvk2",
    ),
    (
        "",
        "$2x$05$CCCCCCCCCCCCCCCCCCCCC.7uG0VCzI2bS7j6ymqJi9CdcdxiRTWNy",
    ),
    (
        "Hello world!",
        "$2x$05$abcdefghijklmnopqrstuu7nFISH/8YdwlXD3lw69A4iBUf6fvWAW",
    ),
    (
        "supercalifragilisticexpialidocious",
        "$2x$04$CCCCCCCCCCCCCCCCCCCCC.mqD8IRcEmTxZ.ChOQZyLHygiTWmqvk2",
    ),
    (
        "",
        "$sm3$rounds=1000$saltstring$DY/RxQGOgn6Cwtu3J3zls23H/HR.msQ00y43IniBULA",
    ),
    (
        "Hello world!",
        "$sm3$rounds=1000$short$Xhljz5ONFk7loiwSG5NnUO1CJHNBHOKVMXCoxiWhfD6",
    ),
    (
        "supercalifragilisticexpialidocious",
        "$sm3$rounds=5000$saltstring$RSPHt7ENpT.WkuEBVt67lSATvV9gXg4pvuOpGl02yrD",
    ),
    (
        "",
        "$6$rounds=1000$saltstring$CF.N.0BYYN72qUcyvvSEsw6BVOF30ljypIAf09OO9srNHWPxyxF8MeuK7MXWjGoVlM.3yAAk/owEEJQEYuWsY1",
    ),
    (
        "Hello world!",
        "$6$rounds=1000$short$BM3/GjEUABzKYsQf5Qb5BAuG3hyEj/vNWgdM4jw3CWiBptFRQUVDqFjOd2yMP3RtngUR3G9paxHlcOBgWVNJw.",
    ),
    (
        "supercalifragilisticexpialidocious",
        "$6$saltstring$2xhSY.YhTn1fOh3W8NMjyXQyU971s1FC0M2LbQGIaM5ZZXSqcoHxvq7J7YBVMMuDZH312czlbPFvfxWUvqlT10",
    ),
    (
        "",
        "$5$rounds=1000$saltstring$TzAJABAaJwl111nyuH1uQy8kjHahyMHq1D7Y09hLQV1",
    ),
    (
        "Hello world!",
        "$5$rounds=1000$short$Zn1jA7vGSJxSOcxz82BehM5YBK0V0FxI3Muhq4iKhwC",
    ),
    (
        "supercalifragilisticexpialidocious",
        "$5$saltstring$fiernEL6ChiHc7nPHkXcjjM9wcR1JiujSpO3M9PxVO3",
    ),
    ("", "$1$CCCCCCCC$3VEFvYjOvLeslZkqpLoqn."),
    ("Hello world!", "$1$abcdefgh$fzmjzFdo5nMtBG8gtud5e0"),
    (
        "supercalifragilisticexpialidocious",
        "$1$CCCCCCCC$e03M.JG85W/Ceg0Jmit7P0",
    ),
];
