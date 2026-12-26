use super::*;
use crate::hexdecoct::hexmem;

#[test]
fn vectors() {
    // From `echo -n INPUT | openssl dgst -sha256 -hmac KEY`.
    let one = |key: &str, input: &str, expected: &str| {
        assert_eq!(hexmem(hmac_sha256(key, input)), expected)
    };
    one(
        "waldo",
        "",
        "cadd5e42114351181f3abff477641d88efb57d2b5641a1e5c6d623363a6d3bad",
    );
    one(
        "waldo",
        "baldohaldo",
        "c47ad5031ba21605e52c6ca68090d66a2dd5ccf84efa4bace15361a8cba63cda",
    );
    one(
        "waldo",
        "baldo haldo",
        "4e8974ad6c08b98cc2519cd1e27aa7195769fcf86db1dd7ceaab4d44c490ad69",
    );
    one(
        "waldo",
        "baldo 4e8974ad6c08b98cc2519cd1e27aa7195769fcf86db1dd7ceaab4d44c490ad69 haldo",
        "039f3df430b19753ffb493e5b90708f75c5210b63c6bcbef3374eb3f0a3f97f7",
    );
    one(
        "4e8974ad6c08b98cc2519cd1e27aa7195769fcf86db1dd7ceaab4d44c490ad69",
        "baldo haldo",
        "c4cfaf48077cbb0bbd177a09e59ec4c248f4ca771503410f5b54b98d88d2f47b",
    );
    one(
        "4e8974ad6c08b98cc2519cd1e27aa7195769fcf86db1dd7ceaab4d44c490ad69",
        "supercalifragilisticexpialidocious",
        "2c059e7a63c4c3b23f47966a65fd2f8a2f5d7161e2e90d78ff68866b5c375cb7",
    );
    one(
        "4e8974ad6c08b98cc2519cd1e27aa7195769fcf86db1dd7ceaab4d44c490ad69c47ad5031ba21605e52c6ca68090d66a2dd5ccf84efa4bace15361a8cba63cda",
        "supercalifragilisticexpialidocious",
        "1dd1d1d45b9d9f9673dc9983c968c46ff3168e03cfeb4156a219eba1af4cff5f",
    );
}
