//! TPMs that are broken, or that somebody has put in the place of the real one

use super::*;
use crate::tpm2_util::{tpm2_pcr_read, tpm2_tpml_pcr_selection_from_mask};
use crate::tss::mu::{Reader, put_2b, put_u16, put_u32};

/// Answers with what the function makes of the command: the code of it, and what follows. More than 1000 commands are too many.
pub(crate) struct Fake<F>(pub F, pub u32);

impl<F: FnMut(TPM2_CC, &[u8]) -> std::result::Result<Vec<u8>, TPM2_RC>> Tcti for Fake<F> {
    fn transceive(&mut self, command: &[u8]) -> std::result::Result<Vec<u8>, Tss2Rc> {
        self.1 += 1;
        assert!(self.1 <= 1000, "asked again and again");
        let mut r = Reader::new(&command[6..]);
        let code = r.u32().unwrap();
        let (rc, body) = match (self.0)(code, r.remaining()) {
            Ok(body) => (0, body),
            Err(rc) => (rc, Vec::new()),
        };
        let mut response = Vec::new();
        put_u16(&mut response, TPM2_ST_NO_SESSIONS);
        put_u32(&mut response, 10 + body.len() as u32);
        put_u32(&mut response, rc);
        response.extend(body);
        Ok(response)
    }
}

/// A context with a TPM that was asked nothing yet
pub(crate) fn context_of(tcti: impl Tcti + 'static) -> Tpm2Context {
    Tpm2Context(Rc::new(Inner {
        esys: Esys::new(Box::new(tcti)),
        tcti: (String::new(), String::new()),
        capability_algorithms: Vec::new(),
        capability_commands: Vec::new(),
        capability_ecc_curves: Vec::new(),
        capability_pcrs: Vec::new(),
        max_nv_buffer_size: 512,
    }))
}

/// Always tells the same, and that there is more. Of the PCRs it only has the second one, whatever it is asked for.
fn repeats(code: TPM2_CC, parameters: &[u8]) -> std::result::Result<Vec<u8>, TPM2_RC> {
    let mut out = Vec::new();
    if code == TPM2_CC_PCR_Read {
        put_u32(&mut out, 1);
        put_u32(&mut out, 1);
        put_u16(&mut out, TPM2_ALG_SHA256);
        out.extend([3, 2, 0, 0]);
        put_u32(&mut out, 1);
        put_2b(&mut out, &[7; 32]);
        return Ok(out);
    }
    let mut r = Reader::new(parameters);
    let (capability, property) = (r.u32().unwrap(), r.u32().unwrap());
    out.push(u8::from(capability != TPM2_CAP_PCRS));
    put_u32(&mut out, capability);
    put_u32(&mut out, 1);
    match capability {
        TPM2_CAP_ALGS => {
            put_u16(&mut out, TPM2_ALG_RSA);
            put_u32(&mut out, 0);
        }
        TPM2_CAP_COMMANDS => put_u32(&mut out, TPM2_CC_FIRST),
        TPM2_CAP_ECC_CURVES => put_u16(&mut out, TPM2_ECC_NIST_P256),
        TPM2_CAP_PCRS => {
            put_u16(&mut out, TPM2_ALG_SHA256);
            out.extend([3, 0xff, 0xff, 0xff]);
        }
        TPM2_CAP_TPM_PROPERTIES => {
            put_u32(&mut out, property);
            put_u32(&mut out, 1024);
        }
        // The last one that there can be
        _ => put_u32(&mut out, u32::MAX),
    }
    Ok(out)
}

#[test]
fn more_of_the_same_is_not_asked_for() {
    let esys = Esys::new(Box::new(Fake(repeats, 0)));
    let c = cache_capabilities(esys, (String::new(), String::new())).unwrap();
    assert_eq!(c.capability_algorithms.len(), 2);
    assert_eq!(c.capability_commands.len(), 2);
    assert_eq!(c.capability_ecc_curves.len(), 2);

    let c = context_of(Fake(repeats, 0));
    let handles = tpm2_get_capability_handles(&c, TPM2_PERSISTENT_FIRST, usize::MAX);
    assert_eq!(handles, Ok(vec![u32::MAX]));
}

#[test]
fn other_pcrs_than_those_asked_for() {
    let read = |mask| {
        let c = context_of(Fake(repeats, 0));
        tpm2_pcr_read(
            &c,
            &tpm2_tpml_pcr_selection_from_mask(mask, TPM2_ALG_SHA256),
        )
    };
    assert_eq!(read(2).unwrap().len(), 1);
    assert_eq!(read(1), Err(Errno::ENOTRECOVERABLE));
    assert_eq!(read(3), Err(Errno::ENOTRECOVERABLE));
}
