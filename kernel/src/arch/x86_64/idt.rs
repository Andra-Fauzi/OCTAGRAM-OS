//! IDT (Interrupt Descriptor Table): bikin 256 entry, isi exception
//! CPU yang penting (#DE, #BP, #NMI, #DF, #GP, #PF) dengan stub
//! spesifik, sisanya (vector 33..255) dengan stub generik dari
//! `interrupt.rs`, lalu load lewat `lidt`.

use super::interrupt::{self, qca9377_irq_stub, syscall_stub, timer_irq_stub, xhci_irq_stub};
use super::interrupt::{
    breakpoint_stub, debug_stub, divide_error_stub, double_fault_stub,
    general_protection_fault_stub, nmi_stub, page_fault_stub,
};
use core::arch::asm;

// Layout memori harus persis sesuai spec IDT gate descriptor -- field
// individual dibaca CPU lewat `lidt`, bukan lewat kode Rust, makanya
// banyak yang "never read" dari sudut pandang compiler.
#[allow(dead_code)]
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IdtEntry {
    offset_low: u16,
    selector: u16,
    ist: u8,
    type_attr: u8,
    offset_mid: u16,
    offset_high: u32,
    zero: u32,
}

impl IdtEntry {
    const fn missing() -> Self {
        Self {
            offset_low: 0,
            selector: 0,
            ist: 0,
            type_attr: 0,
            offset_mid: 0,
            offset_high: 0,
            zero: 0,
        }
    }

    fn new(handler: u64, selector: u16) -> Self {
        Self {
            offset_low: handler as u16,
            selector,
            ist: 0,
            type_attr: 0x8E, // Present, Ring0, 64-bit Interrupt Gate
            offset_mid: (handler >> 16) as u16,
            offset_high: (handler >> 32) as u32,
            zero: 0,
        }
    }

    /// Pakai stack IST ke-`index` (1-based) untuk handler ini.
    fn with_ist(mut self, index: u8) -> Self {
        self.ist = index;
        self
    }

    fn new_user_callable(handler: u64, selector: u16) -> Self {
        let mut entry = Self::new(handler, selector);
        entry.type_attr = 0xEE;
        entry
    }
}

#[allow(dead_code)]
#[repr(C, packed)]
struct IdtDescriptor {
    limit: u16,
    base: u64,
}

static mut IDT: [IdtEntry; 256] = [IdtEntry::missing(); 256];

pub unsafe fn load_idt() {
    // Semua penulisan ke `static mut IDT` & inline asm wajib eksplisit
    // `unsafe { }` di edisi 2024 (unsafe_op_in_unsafe_fn).
    unsafe {
        IDT[0] = IdtEntry::new(divide_error_stub as u64, 0x08);
        IDT[1] = IdtEntry::new(debug_stub as u64, 0x08);
        IDT[2] = IdtEntry::new(nmi_stub as u64, 0x08);
        IDT[3] = IdtEntry::new(breakpoint_stub as u64, 0x08);
        // #DF memakai IST1 (`DOUBLE_FAULT_STACK` di gdt.rs) supaya crash
        // akibat stack overflow (mis. rekursi parser) tetap bisa dicetak.
        IDT[8] = IdtEntry::new(double_fault_stub as u64, 0x08).with_ist(1);
        IDT[4] = IdtEntry::new(interrupt::exception_stub4 as u64, 0x08);
        IDT[5] = IdtEntry::new(interrupt::exception_stub5 as u64, 0x08);
        IDT[6] = IdtEntry::new(interrupt::exception_stub6 as u64, 0x08);
        IDT[7] = IdtEntry::new(interrupt::exception_stub7 as u64, 0x08);
        IDT[9] = IdtEntry::new(interrupt::exception_stub9 as u64, 0x08);
        IDT[10] = IdtEntry::new(interrupt::exception_stub10 as u64, 0x08);
        IDT[11] = IdtEntry::new(interrupt::exception_stub11 as u64, 0x08);
        IDT[12] = IdtEntry::new(interrupt::exception_stub12 as u64, 0x08);
        IDT[13] = IdtEntry::new(general_protection_fault_stub as u64, 0x08);
        IDT[14] = IdtEntry::new(page_fault_stub as u64, 0x08);
        IDT[15] = IdtEntry::new(interrupt::exception_stub15 as u64, 0x08);
        IDT[16] = IdtEntry::new(interrupt::exception_stub16 as u64, 0x08);
        IDT[17] = IdtEntry::new(interrupt::exception_stub17 as u64, 0x08);
        IDT[18] = IdtEntry::new(interrupt::exception_stub18 as u64, 0x08);
        IDT[19] = IdtEntry::new(interrupt::exception_stub19 as u64, 0x08);
        IDT[20] = IdtEntry::new(interrupt::exception_stub20 as u64, 0x08);
        IDT[21] = IdtEntry::new(interrupt::exception_stub21 as u64, 0x08);
        IDT[22] = IdtEntry::new(interrupt::exception_stub22 as u64, 0x08);
        IDT[23] = IdtEntry::new(interrupt::exception_stub23 as u64, 0x08);
        IDT[24] = IdtEntry::new(interrupt::exception_stub24 as u64, 0x08);
        IDT[25] = IdtEntry::new(interrupt::exception_stub25 as u64, 0x08);
        IDT[26] = IdtEntry::new(interrupt::exception_stub26 as u64, 0x08);
        IDT[27] = IdtEntry::new(interrupt::exception_stub27 as u64, 0x08);
        IDT[28] = IdtEntry::new(interrupt::exception_stub28 as u64, 0x08);
        IDT[29] = IdtEntry::new(interrupt::exception_stub29 as u64, 0x08);
        IDT[30] = IdtEntry::new(interrupt::exception_stub30 as u64, 0x08);
        IDT[31] = IdtEntry::new(interrupt::exception_stub31 as u64, 0x08);
        // ... isi vector lain
        IDT[32] = IdtEntry::new(timer_irq_stub as u64, 0x08);
        IDT[33] = IdtEntry::new(interrupt::irq33 as u64, 0x08);
        IDT[34] = IdtEntry::new(interrupt::irq34 as u64, 0x08);
        IDT[35] = IdtEntry::new(interrupt::irq35 as u64, 0x08);
        IDT[36] = IdtEntry::new(interrupt::irq36 as u64, 0x08);
        IDT[37] = IdtEntry::new(interrupt::irq37 as u64, 0x08);
        IDT[38] = IdtEntry::new(interrupt::irq38 as u64, 0x08);
        IDT[39] = IdtEntry::new(interrupt::irq39 as u64, 0x08);
        IDT[40] = IdtEntry::new(interrupt::irq40 as u64, 0x08);
        IDT[41] = IdtEntry::new(interrupt::irq41 as u64, 0x08);
        IDT[42] = IdtEntry::new(interrupt::irq42 as u64, 0x08);
        IDT[43] = IdtEntry::new(interrupt::irq43 as u64, 0x08);
        IDT[44] = IdtEntry::new(interrupt::irq44 as u64, 0x08);
        IDT[45] = IdtEntry::new(interrupt::irq45 as u64, 0x08);
        IDT[46] = IdtEntry::new(interrupt::irq46 as u64, 0x08);
        IDT[47] = IdtEntry::new(interrupt::irq47 as u64, 0x08);
        IDT[48] = IdtEntry::new(interrupt::irq48 as u64, 0x08);
        IDT[49] = IdtEntry::new(interrupt::irq49 as u64, 0x08);
        IDT[50] = IdtEntry::new(interrupt::irq50 as u64, 0x08);
        IDT[51] = IdtEntry::new(interrupt::irq51 as u64, 0x08);
        IDT[52] = IdtEntry::new(interrupt::irq52 as u64, 0x08);
        IDT[53] = IdtEntry::new(interrupt::irq53 as u64, 0x08);
        IDT[54] = IdtEntry::new(interrupt::irq54 as u64, 0x08);
        IDT[55] = IdtEntry::new(interrupt::irq55 as u64, 0x08);
        IDT[56] = IdtEntry::new(interrupt::irq56 as u64, 0x08);
        IDT[57] = IdtEntry::new(interrupt::irq57 as u64, 0x08);
        IDT[58] = IdtEntry::new(interrupt::irq58 as u64, 0x08);
        IDT[59] = IdtEntry::new(interrupt::irq59 as u64, 0x08);
        IDT[60] = IdtEntry::new(interrupt::irq60 as u64, 0x08);
        IDT[61] = IdtEntry::new(interrupt::irq61 as u64, 0x08);
        IDT[62] = IdtEntry::new(interrupt::irq62 as u64, 0x08);
        IDT[63] = IdtEntry::new(interrupt::irq63 as u64, 0x08);
        IDT[64] = IdtEntry::new(interrupt::irq64 as u64, 0x08);
        IDT[65] = IdtEntry::new(interrupt::irq65 as u64, 0x08);
        IDT[66] = IdtEntry::new(interrupt::irq66 as u64, 0x08);
        IDT[67] = IdtEntry::new(interrupt::irq67 as u64, 0x08);
        IDT[68] = IdtEntry::new(interrupt::irq68 as u64, 0x08);
        IDT[69] = IdtEntry::new(interrupt::irq69 as u64, 0x08);
        IDT[70] = IdtEntry::new(interrupt::irq70 as u64, 0x08);
        IDT[71] = IdtEntry::new(interrupt::irq71 as u64, 0x08);
        IDT[72] = IdtEntry::new(interrupt::irq72 as u64, 0x08);
        IDT[73] = IdtEntry::new(interrupt::irq73 as u64, 0x08);
        IDT[74] = IdtEntry::new(interrupt::irq74 as u64, 0x08);
        IDT[75] = IdtEntry::new(interrupt::irq75 as u64, 0x08);
        IDT[76] = IdtEntry::new(interrupt::irq76 as u64, 0x08);
        IDT[77] = IdtEntry::new(interrupt::irq77 as u64, 0x08);
        IDT[78] = IdtEntry::new(interrupt::irq78 as u64, 0x08);
        IDT[79] = IdtEntry::new(interrupt::irq79 as u64, 0x08);
        IDT[80] = IdtEntry::new(interrupt::irq80 as u64, 0x08);
        IDT[81] = IdtEntry::new(interrupt::irq81 as u64, 0x08);
        IDT[82] = IdtEntry::new(interrupt::irq82 as u64, 0x08);
        IDT[83] = IdtEntry::new(interrupt::irq83 as u64, 0x08);
        IDT[84] = IdtEntry::new(interrupt::irq84 as u64, 0x08);
        IDT[85] = IdtEntry::new(interrupt::irq85 as u64, 0x08);
        IDT[86] = IdtEntry::new(interrupt::irq86 as u64, 0x08);
        IDT[87] = IdtEntry::new(interrupt::irq87 as u64, 0x08);
        IDT[88] = IdtEntry::new(interrupt::irq88 as u64, 0x08);
        IDT[89] = IdtEntry::new(interrupt::irq89 as u64, 0x08);
        IDT[90] = IdtEntry::new(interrupt::irq90 as u64, 0x08);
        IDT[91] = IdtEntry::new(interrupt::irq91 as u64, 0x08);
        IDT[92] = IdtEntry::new(interrupt::irq92 as u64, 0x08);
        IDT[93] = IdtEntry::new(interrupt::irq93 as u64, 0x08);
        IDT[94] = IdtEntry::new(interrupt::irq94 as u64, 0x08);
        IDT[95] = IdtEntry::new(interrupt::irq95 as u64, 0x08);
        IDT[96] = IdtEntry::new(interrupt::irq96 as u64, 0x08);
        IDT[97] = IdtEntry::new(interrupt::irq97 as u64, 0x08);
        IDT[98] = IdtEntry::new(interrupt::irq98 as u64, 0x08);
        IDT[99] = IdtEntry::new(interrupt::irq99 as u64, 0x08);
        IDT[100] = IdtEntry::new(interrupt::irq100 as u64, 0x08);
        IDT[101] = IdtEntry::new(interrupt::irq101 as u64, 0x08);
        IDT[102] = IdtEntry::new(interrupt::irq102 as u64, 0x08);
        IDT[103] = IdtEntry::new(interrupt::irq103 as u64, 0x08);
        IDT[104] = IdtEntry::new(interrupt::irq104 as u64, 0x08);
        IDT[105] = IdtEntry::new(interrupt::irq105 as u64, 0x08);
        IDT[106] = IdtEntry::new(interrupt::irq106 as u64, 0x08);
        IDT[107] = IdtEntry::new(interrupt::irq107 as u64, 0x08);
        IDT[108] = IdtEntry::new(interrupt::irq108 as u64, 0x08);
        IDT[109] = IdtEntry::new(interrupt::irq109 as u64, 0x08);
        IDT[110] = IdtEntry::new(interrupt::irq110 as u64, 0x08);
        IDT[111] = IdtEntry::new(interrupt::irq111 as u64, 0x08);
        IDT[112] = IdtEntry::new(interrupt::irq112 as u64, 0x08);
        IDT[113] = IdtEntry::new(interrupt::irq113 as u64, 0x08);
        IDT[114] = IdtEntry::new(interrupt::irq114 as u64, 0x08);
        IDT[115] = IdtEntry::new(interrupt::irq115 as u64, 0x08);
        IDT[116] = IdtEntry::new(interrupt::irq116 as u64, 0x08);
        IDT[117] = IdtEntry::new(interrupt::irq117 as u64, 0x08);
        IDT[118] = IdtEntry::new(interrupt::irq118 as u64, 0x08);
        IDT[119] = IdtEntry::new(interrupt::irq119 as u64, 0x08);
        IDT[120] = IdtEntry::new(interrupt::irq120 as u64, 0x08);
        IDT[121] = IdtEntry::new(interrupt::irq121 as u64, 0x08);
        IDT[122] = IdtEntry::new(interrupt::irq122 as u64, 0x08);
        IDT[123] = IdtEntry::new(interrupt::irq123 as u64, 0x08);
        IDT[124] = IdtEntry::new(interrupt::irq124 as u64, 0x08);
        IDT[125] = IdtEntry::new(interrupt::irq125 as u64, 0x08);
        IDT[126] = IdtEntry::new(interrupt::irq126 as u64, 0x08);
        IDT[127] = IdtEntry::new(interrupt::irq127 as u64, 0x08);
        IDT[128] = IdtEntry::new(interrupt::irq128 as u64, 0x08);
        IDT[129] = IdtEntry::new(interrupt::irq129 as u64, 0x08);
        IDT[130] = IdtEntry::new(interrupt::irq130 as u64, 0x08);
        IDT[131] = IdtEntry::new(interrupt::irq131 as u64, 0x08);
        IDT[132] = IdtEntry::new(interrupt::irq132 as u64, 0x08);
        IDT[133] = IdtEntry::new(interrupt::irq133 as u64, 0x08);
        IDT[134] = IdtEntry::new(interrupt::irq134 as u64, 0x08);
        IDT[135] = IdtEntry::new(interrupt::irq135 as u64, 0x08);
        IDT[136] = IdtEntry::new(interrupt::irq136 as u64, 0x08);
        IDT[137] = IdtEntry::new(interrupt::irq137 as u64, 0x08);
        IDT[138] = IdtEntry::new(interrupt::irq138 as u64, 0x08);
        IDT[139] = IdtEntry::new(interrupt::irq139 as u64, 0x08);
        IDT[140] = IdtEntry::new(interrupt::irq140 as u64, 0x08);
        IDT[141] = IdtEntry::new(interrupt::irq141 as u64, 0x08);
        IDT[142] = IdtEntry::new(interrupt::irq142 as u64, 0x08);
        IDT[143] = IdtEntry::new(interrupt::irq143 as u64, 0x08);
        IDT[144] = IdtEntry::new(interrupt::irq144 as u64, 0x08);
        IDT[145] = IdtEntry::new(interrupt::irq145 as u64, 0x08);
        IDT[146] = IdtEntry::new(interrupt::irq146 as u64, 0x08);
        IDT[147] = IdtEntry::new(interrupt::irq147 as u64, 0x08);
        IDT[148] = IdtEntry::new(interrupt::irq148 as u64, 0x08);
        IDT[149] = IdtEntry::new(interrupt::irq149 as u64, 0x08);
        IDT[150] = IdtEntry::new(interrupt::irq150 as u64, 0x08);
        IDT[151] = IdtEntry::new(interrupt::irq151 as u64, 0x08);
        IDT[152] = IdtEntry::new(interrupt::irq152 as u64, 0x08);
        IDT[153] = IdtEntry::new(interrupt::irq153 as u64, 0x08);
        IDT[154] = IdtEntry::new(interrupt::irq154 as u64, 0x08);
        IDT[155] = IdtEntry::new(interrupt::irq155 as u64, 0x08);
        IDT[156] = IdtEntry::new(interrupt::irq156 as u64, 0x08);
        IDT[157] = IdtEntry::new(interrupt::irq157 as u64, 0x08);
        IDT[158] = IdtEntry::new(interrupt::irq158 as u64, 0x08);
        IDT[159] = IdtEntry::new(interrupt::irq159 as u64, 0x08);
        IDT[160] = IdtEntry::new(interrupt::irq160 as u64, 0x08);
        IDT[161] = IdtEntry::new(interrupt::irq161 as u64, 0x08);
        IDT[162] = IdtEntry::new(interrupt::irq162 as u64, 0x08);
        IDT[163] = IdtEntry::new(interrupt::irq163 as u64, 0x08);
        IDT[164] = IdtEntry::new(interrupt::irq164 as u64, 0x08);
        IDT[165] = IdtEntry::new(interrupt::irq165 as u64, 0x08);
        IDT[166] = IdtEntry::new(interrupt::irq166 as u64, 0x08);
        IDT[167] = IdtEntry::new(interrupt::irq167 as u64, 0x08);
        IDT[168] = IdtEntry::new(interrupt::irq168 as u64, 0x08);
        IDT[169] = IdtEntry::new(interrupt::irq169 as u64, 0x08);
        IDT[170] = IdtEntry::new(interrupt::irq170 as u64, 0x08);
        IDT[171] = IdtEntry::new(interrupt::irq171 as u64, 0x08);
        IDT[172] = IdtEntry::new(interrupt::irq172 as u64, 0x08);
        IDT[173] = IdtEntry::new(interrupt::irq173 as u64, 0x08);
        IDT[174] = IdtEntry::new(interrupt::irq174 as u64, 0x08);
        IDT[175] = IdtEntry::new(interrupt::irq175 as u64, 0x08);
        IDT[176] = IdtEntry::new(interrupt::irq176 as u64, 0x08);
        IDT[177] = IdtEntry::new(interrupt::irq177 as u64, 0x08);
        IDT[178] = IdtEntry::new(interrupt::irq178 as u64, 0x08);
        IDT[179] = IdtEntry::new(interrupt::irq179 as u64, 0x08);
        IDT[180] = IdtEntry::new(interrupt::irq180 as u64, 0x08);
        IDT[181] = IdtEntry::new(interrupt::irq181 as u64, 0x08);
        IDT[182] = IdtEntry::new(interrupt::irq182 as u64, 0x08);
        IDT[183] = IdtEntry::new(interrupt::irq183 as u64, 0x08);
        IDT[184] = IdtEntry::new(interrupt::irq184 as u64, 0x08);
        IDT[185] = IdtEntry::new(interrupt::irq185 as u64, 0x08);
        IDT[186] = IdtEntry::new(interrupt::irq186 as u64, 0x08);
        IDT[187] = IdtEntry::new(interrupt::irq187 as u64, 0x08);
        IDT[188] = IdtEntry::new(interrupt::irq188 as u64, 0x08);
        IDT[189] = IdtEntry::new(interrupt::irq189 as u64, 0x08);
        IDT[190] = IdtEntry::new(interrupt::irq190 as u64, 0x08);
        IDT[191] = IdtEntry::new(interrupt::irq191 as u64, 0x08);
        IDT[192] = IdtEntry::new(interrupt::irq192 as u64, 0x08);
        IDT[193] = IdtEntry::new(interrupt::irq193 as u64, 0x08);
        IDT[194] = IdtEntry::new(interrupt::irq194 as u64, 0x08);
        IDT[195] = IdtEntry::new(interrupt::irq195 as u64, 0x08);
        IDT[196] = IdtEntry::new(interrupt::irq196 as u64, 0x08);
        IDT[197] = IdtEntry::new(interrupt::irq197 as u64, 0x08);
        IDT[198] = IdtEntry::new(interrupt::irq198 as u64, 0x08);
        IDT[199] = IdtEntry::new(interrupt::irq199 as u64, 0x08);
        IDT[200] = IdtEntry::new(interrupt::irq200 as u64, 0x08);
        IDT[201] = IdtEntry::new(interrupt::irq201 as u64, 0x08);
        IDT[202] = IdtEntry::new(interrupt::irq202 as u64, 0x08);
        IDT[203] = IdtEntry::new(interrupt::irq203 as u64, 0x08);
        IDT[204] = IdtEntry::new(interrupt::irq204 as u64, 0x08);
        IDT[205] = IdtEntry::new(interrupt::irq205 as u64, 0x08);
        IDT[206] = IdtEntry::new(interrupt::irq206 as u64, 0x08);
        IDT[207] = IdtEntry::new(interrupt::irq207 as u64, 0x08);
        IDT[208] = IdtEntry::new(interrupt::irq208 as u64, 0x08);
        IDT[209] = IdtEntry::new(interrupt::irq209 as u64, 0x08);
        IDT[210] = IdtEntry::new(interrupt::irq210 as u64, 0x08);
        IDT[211] = IdtEntry::new(interrupt::irq211 as u64, 0x08);
        IDT[212] = IdtEntry::new(interrupt::irq212 as u64, 0x08);
        IDT[213] = IdtEntry::new(interrupt::irq213 as u64, 0x08);
        IDT[214] = IdtEntry::new(interrupt::irq214 as u64, 0x08);
        IDT[215] = IdtEntry::new(interrupt::irq215 as u64, 0x08);
        IDT[216] = IdtEntry::new(interrupt::irq216 as u64, 0x08);
        IDT[217] = IdtEntry::new(interrupt::irq217 as u64, 0x08);
        IDT[218] = IdtEntry::new(interrupt::irq218 as u64, 0x08);
        IDT[219] = IdtEntry::new(interrupt::irq219 as u64, 0x08);
        IDT[220] = IdtEntry::new(interrupt::irq220 as u64, 0x08);
        IDT[221] = IdtEntry::new(interrupt::irq221 as u64, 0x08);
        IDT[222] = IdtEntry::new(interrupt::irq222 as u64, 0x08);
        IDT[223] = IdtEntry::new(interrupt::irq223 as u64, 0x08);
        IDT[224] = IdtEntry::new(interrupt::irq224 as u64, 0x08);
        IDT[225] = IdtEntry::new(interrupt::irq225 as u64, 0x08);
        IDT[226] = IdtEntry::new(interrupt::irq226 as u64, 0x08);
        IDT[227] = IdtEntry::new(interrupt::irq227 as u64, 0x08);
        IDT[228] = IdtEntry::new(interrupt::irq228 as u64, 0x08);
        IDT[229] = IdtEntry::new(interrupt::irq229 as u64, 0x08);
        IDT[230] = IdtEntry::new(interrupt::irq230 as u64, 0x08);
        IDT[231] = IdtEntry::new(interrupt::irq231 as u64, 0x08);
        IDT[232] = IdtEntry::new(interrupt::irq232 as u64, 0x08);
        IDT[233] = IdtEntry::new(interrupt::irq233 as u64, 0x08);
        IDT[234] = IdtEntry::new(interrupt::irq234 as u64, 0x08);
        IDT[235] = IdtEntry::new(interrupt::irq235 as u64, 0x08);
        IDT[236] = IdtEntry::new(interrupt::irq236 as u64, 0x08);
        IDT[237] = IdtEntry::new(interrupt::irq237 as u64, 0x08);
        IDT[238] = IdtEntry::new(interrupt::irq238 as u64, 0x08);
        IDT[239] = IdtEntry::new(interrupt::irq239 as u64, 0x08);
        IDT[240] = IdtEntry::new(interrupt::irq240 as u64, 0x08);
        IDT[241] = IdtEntry::new(interrupt::irq241 as u64, 0x08);
        IDT[242] = IdtEntry::new(interrupt::irq242 as u64, 0x08);
        IDT[243] = IdtEntry::new(interrupt::irq243 as u64, 0x08);
        IDT[244] = IdtEntry::new(interrupt::irq244 as u64, 0x08);
        IDT[245] = IdtEntry::new(interrupt::irq245 as u64, 0x08);
        IDT[246] = IdtEntry::new(interrupt::irq246 as u64, 0x08);
        IDT[247] = IdtEntry::new(interrupt::irq247 as u64, 0x08);
        IDT[248] = IdtEntry::new(interrupt::irq248 as u64, 0x08);
        IDT[249] = IdtEntry::new(interrupt::irq249 as u64, 0x08);
        IDT[250] = IdtEntry::new(interrupt::irq250 as u64, 0x08);
        IDT[251] = IdtEntry::new(interrupt::irq251 as u64, 0x08);
        IDT[252] = IdtEntry::new(interrupt::irq252 as u64, 0x08);
        IDT[253] = IdtEntry::new(interrupt::irq253 as u64, 0x08);
        IDT[254] = IdtEntry::new(interrupt::irq254 as u64, 0x08);
        IDT[44] = IdtEntry::new(xhci_irq_stub as u64, 0x08);
        IDT[45] = IdtEntry::new(qca9377_irq_stub as u64, 0x08);
        // The LAPIC SVR uses vector 255 as its spurious interrupt vector.
        IDT[255] = IdtEntry::new(interrupt::spurious_interrupt_stub as u64, 0x08);
        IDT[128] = IdtEntry::new_user_callable(syscall_stub as u64, 0x08);

        let descriptor = IdtDescriptor {
            limit: (core::mem::size_of::<IdtEntry>() * 256 - 1) as u16,
            base: core::ptr::addr_of!(IDT) as u64,
        };

        asm!("lidt [{0}]", in(reg) &descriptor);
    }
}
