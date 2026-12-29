use super::prelude::*;

const MAGIC_AT: usize = 1372;
const UFS2_MAGIC: u32 = 0x1954_0119;
/// The other ones are those of variants of UFS1.
const MAGICS: [u32; 6] = [
    UFS2_MAGIC,
    0x0001_1954,
    0x0019_5612,
    0x0009_5014,
    0x0061_2195,
    0x0523_1994,
];

fn probe_ufs(pr: &mut Probe<'_>, _: &Magic) -> Result<bool> {
    for offset in [0, 8, 64, 256].map(|kib| kib * 1024) {
        let Some(sb) = pr.buffer(offset, 1377)? else {
            return Ok(false);
        };
        let (big, little) = (sb.be32(MAGIC_AT), sb.le32(MAGIC_AT));
        let Some(magic) = MAGICS.into_iter().find(|m| *m == big || *m == little) else {
            continue;
        };
        let is_big = magic == big;
        let field = |at| if is_big { sb.be32(at) } else { sb.le32(at) };
        if magic == UFS2_MAGIC {
            pr.set_version("2");
            pr.set_label(&sb[680..712]);
        } else {
            pr.set_version("1");
        }
        let id = format!("{:08x}{:08x}", field(144), field(148));
        pr.set_formatted_uuid(&sb[144..152], id);
        pr.set_magic(offset + MAGIC_AT as u64, &sb[MAGIC_AT..MAGIC_AT + 4]);
        let fragment_size = field(52);
        pr.set_fsblocksize(fragment_size);
        pr.set_block_size(fragment_size);
        pr.set_fsendianness(if is_big {
            &Endianness::Big
        } else {
            &Endianness::Little
        });
        return Ok(true);
    }
    Ok(false)
}

pub(super) static UFS: IdInfo = IdInfo::new("ufs", Usage::FILESYSTEM, probe_ufs, &[]);
