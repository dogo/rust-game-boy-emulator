use crate::GB::APU;
use crate::GB::PPU;
use crate::GB::joypad::Joypad;
use crate::GB::mbc::MBC;
use crate::GB::model::HardwareModel;
use crate::GB::sgb::Sgb;
use crate::GB::timer::Timer;
use crate::{fill_random, random_u64};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

fn write_save_atomically(path: &Path, temp_path: &Path, data: &[u8]) -> io::Result<()> {
    let permissions = match fs::metadata(path) {
        Ok(metadata) => {
            OpenOptions::new().write(true).open(path)?;
            Some(metadata.permissions())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let mut temp_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp_path)?;
    let result = temp_file.write_all(data).and_then(|_| {
        if let Some(permissions) = permissions {
            temp_file.set_permissions(permissions)?;
        }
        Ok(())
    });
    drop(temp_file);
    // shortcut: sem fsync contra queda de energia; sincronizar arquivo e diretório se essa garantia for exigida.
    let result = result.and_then(|_| fs::rename(temp_path, path));
    if result.is_err() {
        let _ = fs::remove_file(temp_path);
    }
    result
}

fn write_save(path: &str, data: &[u8]) -> Result<(), String> {
    let target = match fs::canonicalize(path) {
        Ok(target) => target,
        Err(error) if error.kind() == io::ErrorKind::NotFound => PathBuf::from(path),
        Err(error) => return Err(format!("{path}: {error}")),
    };
    let temp_path = target.with_file_name(format!(".gbemu-{:016x}.tmp", random_u64()));
    write_save_atomically(&target, &temp_path, data).map_err(|error| format!("{path}: {error}"))
}

pub struct MemoryBus {
    mbc: Box<dyn MBC + Send>,
    wram: [u8; 0x8000], // CGB: 8 bancos de 4 KB; DMG usa apenas bancos 0 e 1
    hram: [u8; 0x7F],   // High RAM (127 bytes)
    timer: Timer,
    pub joypad: Joypad,
    pub sgb: Option<Sgb>,
    pub ppu: PPU::PPU,
    pub apu: APU::APU,
    tima: u8,                  // FF05
    tma: u8,                   // FF06
    tac: u8,                   // FF07
    ie: u8,                    // 0xFFFF
    if_: u8,                   // 0xFF0F
    boot_rom: Option<Vec<u8>>, // Boot ROM (0x100 bytes)
    boot_rom_enabled: bool,    // FF50 controle

    // ===== OAM DMA =====
    oam_dma_active: bool,
    oam_dma_src: u16,
    oam_dma_index: u8,
    oam_dma_cycles: u32,
    oam_dma_value: u8, // Último valor escrito em FF46
    oam_dma_finishing: bool,
    oam_dma_block_delay: u32,
    oam_dma_startup_oam: [u8; 160],
    oam_dma_pending_src: Option<u16>,
    oam_dma_pending_cycles: u32,

    // ===== Serial =====
    serial_sb: u8,                     // FF01 - Serial Transfer Data
    serial_sc: u8,                     // FF02 - Serial Transfer Control
    serial_transfer_active: bool,      // Transferência em andamento
    serial_transfer_cycles: u32,       // Ciclos acumulados da transferência
    serial_clock_source: bool, // true = internal clock (master), false = external clock (slave)
    serial_last_transmitted: u8, // Último byte transmitido (para debug/testes)
    pub serial_output_buffer: Vec<u8>, // Bytes capturados ao completar transferências seriais

    // Contagem de ciclos consumidos pela CPU nesta instrução
    cpu_cycle_log: u32,

    // ===== CGB =====
    pub(crate) model: HardwareModel,
    pub cgb_speed: bool, // false = velocidade normal, true = velocidade dupla
    video_cycle_remainder: u32,
    apu_mcycle_remainder: u32,
    pub key1: u8, // 0xFF4D: bit 0 = solicitação de troca de velocidade
    // HWIO específicos de CGB em modo de compatibilidade
    cgb_hwio_enabled: bool,
    vbk: u8,            // 0xFF4F (bit 0)
    svbk: u8,           // 0xFF70 (bits 0-2; zero seleciona banco 1)
    hdma_regs: [u8; 4], // 0xFF51-0xFF54
    hdma_source: u16,
    hdma_dest: u16,
    hdma_remaining: u8, // blocos de 16 bytes
    hdma_active: bool,
    hdma_status: u8,
    hdma_stall_cycles: u32,
    bcps: u8, // 0xFF68
    ocps: u8, // 0xFF6A
    ff72: u8, // 0xFF72
    ff73: u8, // 0xFF73
    ff75: u8, // 0xFF75
}

impl MemoryBus {
    pub(crate) fn set_model(&mut self, model: HardwareModel) {
        self.model = model;
        self.ppu
            .set_cgb_mode(model.is_cgb() && self.mbc.read_rom(0x0143) & 0x80 != 0);
        self.apu.set_cgb_mode(model.is_cgb());
        self.set_cgb_compat_hwio(model.is_cgb());
        self.sgb = model.is_sgb().then(|| {
            let supported = self.mbc.read_rom(0x0146) == 0x03 && self.mbc.read_rom(0x014B) == 0x33;
            Sgb::new(supported)
        });
    }

    pub fn is_cgb_mode(&self) -> bool {
        self.ppu.is_cgb_mode()
    }

    fn wram_index(&self, address: u16) -> usize {
        let base = if address >= 0xE000 {
            address - 0x2000
        } else {
            address
        };
        if base < 0xD000 {
            (base - 0xC000) as usize
        } else {
            let bank = if self.is_cgb_mode() {
                self.svbk.max(1)
            } else {
                1
            };
            bank as usize * 0x1000 + (base - 0xD000) as usize
        }
    }

    /// Retorna true se Joypad deve acordar do STOP (detecta novo botão pressionado)
    /// Alguma linha P10-P13 em zero: botão pressionado em um grupo selecionado
    pub fn joypad_line_low(&self) -> bool {
        self.joypad.read() & 0x0F != 0x0F
    }
    #[inline]
    fn lcd_on(&self) -> bool {
        (self.ppu.lcdc & 0x80) != 0
    }
    /// Retorna true apenas se a boot ROM foi mapeada.
    pub fn load_boot_rom(&mut self, data: Vec<u8>) -> bool {
        if data.len() == 0x100 {
            self.boot_rom = Some(data);
            self.boot_rom_enabled = true;
            true
        } else {
            eprintln!("Boot ROM inválida: esperado 256 bytes");
            false
        }
    }

    #[inline]
    pub fn get_ie(&self) -> u8 {
        self.ie
    }

    /// Inicializa o DIV para um valor específico (estado pós-boot)
    pub fn set_div(&mut self, value: u8) {
        self.timer.set_div(value);
    }

    /// Inicializa o div_counter completo (16-bit) para o estado pós-boot exato
    pub fn set_div_counter(&mut self, value: u16) {
        self.timer.set_div_counter(value);
    }

    #[inline]
    pub fn get_if(&self) -> u8 {
        self.if_
    }

    /// Limpa bits específicos de IF e reflete no registrador mapeado em 0xFF0F
    #[inline]
    pub fn clear_if_bits(&mut self, mask: u8) {
        self.if_ &= !mask;
    }

    /// Seta o bit de interrupção do Joypad (IF bit 4)
    pub fn request_joypad_interrupt(&mut self) {
        self.if_ |= 0x10;
    }

    pub fn load_cart_ram(&mut self, path: &str) -> io::Result<()> {
        let data = fs::read(path).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound && fs::symlink_metadata(path).is_ok() {
                io::Error::new(io::ErrorKind::InvalidData, "destino do save não encontrado")
            } else {
                error
            }
        })?;
        self.mbc
            .load_ram(&data)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    /// Grava a RAM do cartucho em `path`; sem RAM a gravar, não faz nada
    pub fn save_cart_ram(&self, path: &str) -> Result<(), String> {
        self.mbc
            .save_ram()
            .map_or(Ok(()), |data| write_save(path, &data))
    }

    /// Grava mudanças de RAM e ajustes explícitos do RTC. O avanço natural do
    /// relógio é recuperado pelo horário salvo.
    pub fn save_cart_ram_if_changed(
        &mut self,
        path: &str,
        last: &mut Option<Vec<u8>>,
    ) -> Result<(), String> {
        let ram = self.mbc.ram();
        if last.as_deref() != Some(ram) || self.mbc.rtc_dirty() {
            self.save_cart_ram(path)?;
            *last = Some(ram.to_vec());
            self.mbc.clear_rtc_dirty();
        }
        Ok(())
    }

    pub fn new(mbc: Box<dyn MBC + Send>) -> Self {
        Self::new_with_model(mbc, HardwareModel::DmgAbc)
    }

    pub fn new_with_model(mbc: Box<dyn MBC + Send>, model: HardwareModel) -> Self {
        let mut wram = [0u8; 0x8000];
        let mut hram = [0u8; 0x7F];
        fill_random(&mut wram);
        fill_random(&mut hram);
        let mut bus = Self {
            mbc,
            wram,
            hram,
            timer: Timer::new(),
            joypad: Joypad::new(),
            sgb: None,
            ppu: PPU::PPU::new(),
            apu: APU::APU::new(),
            tima: 0,
            tma: 0,
            tac: 0,
            ie: 0,
            if_: 0,
            boot_rom: None, // Boot ROM (0x100 bytes)
            boot_rom_enabled: false,
            oam_dma_active: false,
            oam_dma_src: 0,
            oam_dma_index: 0,
            oam_dma_cycles: 0,
            oam_dma_value: 0xFF,
            oam_dma_finishing: false,
            oam_dma_block_delay: 0,
            oam_dma_startup_oam: [0; 160],
            oam_dma_pending_src: None,
            oam_dma_pending_cycles: 0,
            serial_sb: 0x00,
            serial_sc: 0x7E, // bits não usados em 1
            serial_transfer_active: false,
            serial_transfer_cycles: 0,
            serial_clock_source: false,
            serial_last_transmitted: 0x00,
            serial_output_buffer: Vec::new(),
            cpu_cycle_log: 0,
            model,
            cgb_speed: false,
            video_cycle_remainder: 0,
            apu_mcycle_remainder: 0,
            key1: 0,
            cgb_hwio_enabled: false,
            vbk: 0,
            svbk: 0,
            hdma_regs: [0; 4],
            hdma_source: 0,
            hdma_dest: 0x8000,
            hdma_remaining: 0,
            hdma_active: false,
            hdma_status: 0xFF,
            hdma_stall_cycles: 0,
            bcps: 0,
            ocps: 0,
            ff72: 0,
            ff73: 0,
            ff75: 0,
        };
        bus.set_model(model);
        bus
    }

    pub fn set_cgb_compat_hwio(&mut self, enabled: bool) {
        self.cgb_hwio_enabled = enabled;
        self.ppu.cgb_mode2_vblank_stat_quirk = enabled;
        if enabled {
            self.vbk = 0;
            self.svbk = 0;
            self.bcps = 0xC8;
            self.ocps = 0xD0;
            self.ff72 = 0x00;
            self.ff73 = 0x00;
            self.ff75 = 0x8F;
        } else {
            self.vbk = 0;
            self.svbk = 0;
            self.bcps = 0;
            self.ocps = 0;
            self.ff72 = 0;
            self.ff73 = 0;
            self.ff75 = 0;
        }
    }

    pub fn read(&self, address: u16) -> u8 {
        // Durante OAM DMA, OAM fica bloqueada para a CPU. Endereços
        // adjacentes como $FDFE/$FDFF continuam visíveis e são usados por
        // testes de timing que leem o byte alto exatamente em $FE00.
        if self.oam_dma_finishing && (0xFE00..=0xFE9F).contains(&address) {
            return 0xFF;
        }
        if self.oam_dma_active
            && self.oam_dma_block_delay > 0
            && (0xFE00..=0xFE9F).contains(&address)
        {
            return self.oam_dma_startup_oam[(address - 0xFE00) as usize];
        }
        if self.oam_dma_active && (0xFE00..=0xFE9F).contains(&address) {
            return 0xFF;
        }
        // Boot ROM mapeada em 0x0000–0x00FF enquanto boot_rom_enabled
        if address <= 0x00FF && self.boot_rom_enabled {
            if let Some(ref rom) = self.boot_rom {
                return rom[address as usize];
            }
        }

        match address {
            0x0000..=0x7FFF => self.mbc.read_rom(address),
            // VRAM: bloqueada em mode 3 se LCD on
            0x8000..=0x9FFF => {
                if self.ppu.cpu_vram_blocked() {
                    0xFF
                } else if self.is_cgb_mode() && self.vbk != 0 {
                    self.ppu.read_vram_bank1(address)
                } else {
                    self.ppu.read_vram(address)
                }
            }
            0xA000..=0xBFFF => self.mbc.read_ram(address),
            0xC000..=0xFDFF => self.wram[self.wram_index(address)],
            // OAM: bloqueada em mode 2/3 e durante DMA
            0xFE00..=0xFE9F => {
                if self.ppu.cpu_oam_blocked() || self.oam_dma_active {
                    0xFF
                } else {
                    self.ppu.read_oam(address)
                }
            }
            0xFF00 => {
                let value = self.joypad.read();
                self.sgb.as_ref().map_or(value, |sgb| sgb.read_joyp(value))
            }
            0xFF01 => self.serial_sb,
            0xFF02 => {
                // Bit 7: Transfer Start Flag (read-only durante transferência)
                // Bits 1-6: Não usados, sempre leem como 1
                // Bit 0: Clock Source (readable)
                let transfer_flag = if self.serial_transfer_active {
                    0x80
                } else {
                    0x00
                };
                transfer_flag | 0x7E | (if self.serial_clock_source { 0x01 } else { 0x00 })
            }
            0xFF04 => self.timer.read_div(),
            0xFF05 => self.tima,
            0xFF06 => self.tma,
            0xFF07 => (self.tac & 0x07) | 0xF8, // bits 0-2 são TAC real, bits 3-7 leem como 1
            0xFF0F => self.if_ | 0xE0,          // bits 5-7 sempre leem como 1 no DMG
            0xFF10..=0xFF3F => self.apu.read_register(address),
            0xFF40..=0xFF45 => self.ppu.read_register(address),
            0xFF46 => self.oam_dma_value,
            0xFF47..=0xFF4B => self.ppu.read_register(address),
            0xFF4D => {
                // KEY1: registrador de troca de velocidade (apenas CGB)
                // Bit 7 = velocidade atual (0=normal, 1=dupla), Bit 0 = solicitação pendente
                // Bits 1-6 sempre leem como 1
                if self.is_cgb_mode() {
                    (self.cgb_speed as u8) << 7 | 0x7E | (self.key1 & 0x01)
                } else {
                    0xFF
                }
            }
            0xFF4F => {
                if self.cgb_hwio_enabled {
                    0xFE | (self.vbk & 0x01)
                } else {
                    0xFF
                }
            }
            0xFF51..=0xFF54 => 0xFF,
            0xFF55 => {
                if self.is_cgb_mode() {
                    self.hdma_status
                } else {
                    0xFF
                }
            }
            0xFF68 => {
                if self.cgb_hwio_enabled {
                    self.bcps
                } else {
                    0xFF
                }
            }
            0xFF69 => {
                if self.is_cgb_mode() {
                    self.ppu.read_cgb_palette(false, self.bcps)
                } else {
                    0xFF
                }
            }
            0xFF6A => {
                if self.cgb_hwio_enabled {
                    self.ocps
                } else {
                    0xFF
                }
            }
            0xFF6B => {
                if self.is_cgb_mode() {
                    self.ppu.read_cgb_palette(true, self.ocps)
                } else {
                    0xFF
                }
            }
            0xFF70 => {
                if self.is_cgb_mode() {
                    0xF8 | self.svbk
                } else {
                    0xFF
                }
            }
            0xFF72 => {
                if self.cgb_hwio_enabled {
                    self.ff72
                } else {
                    0xFF
                }
            }
            0xFF73 => {
                if self.cgb_hwio_enabled {
                    self.ff73
                } else {
                    0xFF
                }
            }
            0xFF75 => {
                if self.cgb_hwio_enabled {
                    self.ff75
                } else {
                    0xFF
                }
            }
            0xFF76 | 0xFF77 => {
                if self.cgb_hwio_enabled {
                    0x00
                } else {
                    0xFF
                }
            }
            0xFF80..=0xFFFE => self.hram[(address - 0xFF80) as usize],
            0xFFFF => self.ie,
            _ => 0xFF,
        }
    }

    pub fn write(&mut self, address: u16, value: u8) {
        // Durante OAM DMA, escritas em OAM ficam bloqueadas para a CPU.
        if self.oam_dma_finishing && (0xFE00..=0xFE9F).contains(&address) {
            return;
        }
        if self.oam_dma_active && (0xFE00..=0xFE9F).contains(&address) {
            // Escrita ignorada
            return;
        }
        if address == 0xFF50 {
            if self.boot_rom_enabled && (value & 0x01) != 0 {
                self.boot_rom_enabled = false;
            }
            return;
        }

        // OAM DMA: escrever em FF46 inicia transferência
        if address == 0xFF46 {
            self.oam_dma_value = value;
            self.start_oam_dma(value);
            return;
        }

        match address {
            0x0000..=0x7FFF => self.mbc.write_register(address, value),
            // VRAM: bloqueada em mode 3 se LCD on
            0x8000..=0x9FFF => {
                if self.ppu.cpu_vram_write_blocked() {
                    // escrita ignorada
                } else if self.is_cgb_mode() && self.vbk != 0 {
                    self.ppu.write_vram_bank1(address, value);
                } else {
                    self.ppu.write_vram(address, value);
                }
            }
            0xA000..=0xBFFF => self.mbc.write_ram(address, value),
            0xC000..=0xFDFF => self.wram[self.wram_index(address)] = value,
            // OAM: bloqueada em mode 2/3 e durante DMA
            0xFE00..=0xFE9F => {
                if self.ppu.cpu_oam_write_blocked() || self.oam_dma_active {
                    // escrita ignorada
                } else {
                    self.ppu.write_oam(address, value);
                }
            }
            0xFF00 => {
                self.joypad.write(value);
                if let Some(sgb) = &mut self.sgb {
                    sgb.write_joyp(value);
                }
            }
            0xFF01 => {
                // SB pode ser escrito mesmo durante transferência (mas não é recomendado)
                self.serial_sb = value;
                // Guarda o último byte escrito para uso em testes/debug
                if !self.serial_transfer_active {
                    self.serial_last_transmitted = value;
                }
            }
            0xFF02 => {
                // SC: bits 1-6 são write-only (não usados)
                // Bit 0: Clock Source (0=external/slave, 1=internal/master)
                // Bit 7: Transfer Start Flag
                let old_transfer_start = (self.serial_sc & 0x80) != 0;
                let new_transfer_start = (value & 0x80) != 0;
                let clock_source = (value & 0x01) != 0;

                self.serial_clock_source = clock_source;
                self.serial_sc = value & 0b1000_0001;

                // Inicia transferência se bit 7 mudou de 0 para 1
                if !old_transfer_start && new_transfer_start {
                    self.start_serial_transfer();
                }
            }
            0xFF04 => {
                let (new_tima, new_if, events) =
                    self.timer
                        .reset_div(self.tima, self.tac, self.if_, self.cgb_speed);
                self.tima = new_tima;
                self.if_ = new_if;
                // Processa eventos do APU
                if events.apu_div_event {
                    self.apu.div_event();
                }
                if events.apu_div_secondary {
                    self.apu.div_secondary_event();
                }
            }
            0xFF05 => {
                // IMPORTANTE: Segundo Pan Docs:
                // - Escrever em TIMA durante ciclo A (Reloading) cancela o overflow
                // - Escrever em TIMA durante ciclo B (Reloaded): "TIMA constantly copies its input,
                //   so it updates together with TMA". Isso significa que a escrita vai através,
                //   mas será sobrescrita no final do ciclo se TMA mudar.
                //   Para o teste funcionar, precisamos atualizar TIMA imediatamente.
                if self.timer.notify_tima_write(self.tac) {
                    self.tima = value;
                }
            }
            0xFF06 => {
                // IMPORTANTE: Segundo Pan Docs, escrever em TMA durante o ciclo B
                // terá o mesmo valor copiado para TIMA também, no mesmo ciclo
                self.tma = value;
                // Notifica o Timer sobre a escrita em TMA para que ele use o valor atualizado no reload
                self.timer.notify_tma_write(value);
                // Se estamos no ciclo B (Reloaded), atualiza TIMA também
                if self.timer.is_reloading_tima() {
                    self.tima = value;
                }
            }
            0xFF07 => {
                let (new_tima, new_if) = self.timer.write_tac(self.tima, self.tac, value, self.if_);
                self.tima = new_tima;
                self.if_ = new_if;
                self.tac = value;
            }
            0xFF0F => {
                // Escrever em IF substitui o valor (permite forçar interrupções para testes)
                self.if_ = value;
            }
            0xFF10..=0xFF3F => self.apu.write_register(address, value),
            0xFF40..=0xFF4B => {
                self.ppu.write_register(address, value, &mut self.if_);
                if address == 0xFF40 && !self.lcd_on() && self.hdma_active {
                    while self.hdma_active {
                        self.transfer_hdma_block();
                    }
                }
            }
            0xFF4D => {
                // KEY1: apenas bit 0 é gravável (solicitação de troca de velocidade)
                if self.is_cgb_mode() {
                    self.key1 = value & 0x01;
                }
            }
            0xFF4F => {
                if self.cgb_hwio_enabled {
                    self.vbk = value & 0x01;
                }
            }
            0xFF51..=0xFF54 => {
                if self.is_cgb_mode() {
                    self.hdma_regs[(address - 0xFF51) as usize] = value;
                }
            }
            0xFF55 => {
                if self.is_cgb_mode() {
                    self.start_hdma(value);
                }
            }
            0xFF68 => {
                if self.cgb_hwio_enabled {
                    self.bcps = (value & 0xBF) | 0x40;
                }
            }
            0xFF69 => {
                if self.is_cgb_mode() {
                    self.ppu.write_cgb_palette(false, self.bcps, value);
                    if self.bcps & 0x80 != 0 {
                        self.bcps = (self.bcps & 0xC0) | (self.bcps.wrapping_add(1) & 0x3F);
                    }
                }
            }
            0xFF6A => {
                if self.cgb_hwio_enabled {
                    self.ocps = (value & 0xBF) | 0x40;
                }
            }
            0xFF6B => {
                if self.is_cgb_mode() {
                    self.ppu.write_cgb_palette(true, self.ocps, value);
                    if self.ocps & 0x80 != 0 {
                        self.ocps = (self.ocps & 0xC0) | (self.ocps.wrapping_add(1) & 0x3F);
                    }
                }
            }
            0xFF70 => {
                if self.is_cgb_mode() {
                    self.svbk = value & 0x07;
                }
            }
            0xFF72 => {
                if self.cgb_hwio_enabled {
                    self.ff72 = value;
                }
            }
            0xFF73 => {
                if self.cgb_hwio_enabled {
                    self.ff73 = value;
                }
            }
            0xFF75 => {
                if self.cgb_hwio_enabled {
                    self.ff75 = 0x8F | (value & 0x70);
                }
            }
            0xFF76 | 0xFF77 => {}
            0xFF80..=0xFFFE => self.hram[(address - 0xFF80) as usize] = value,
            0xFFFF => {
                self.ie = value;
            }
            _ => {}
        }
    }

    /// Inicia uma transferência OAM DMA a partir de `value << 8`
    pub fn start_oam_dma(&mut self, value: u8) {
        let src = (value as u16) << 8;
        if self.oam_dma_active || self.oam_dma_finishing || self.oam_dma_pending_src.is_some() {
            self.oam_dma_pending_src = Some(src);
            self.oam_dma_pending_cycles = 4;
        } else {
            self.oam_dma_src = src;
            self.oam_dma_index = 0;
            self.oam_dma_cycles = 0;
            self.oam_dma_active = true;
            self.oam_dma_finishing = false;
            self.oam_dma_block_delay = 8;
            self.oam_dma_startup_oam = self.ppu.oam;
        }
    }

    /// Endereço que o OAM DMA acabou de ler, quando a CPU disputa o barramento dele.
    /// DMG: barramento principal (ROM, SRAM, WRAM) ou de VRAM; modelo do SameBoy
    /// (`is_addr_in_dma_use`). O CGB separa os barramentos e não entra aqui.
    fn oam_dma_conflict(&self, address: u16) -> Option<u16> {
        if self.is_cgb_mode()
            || self.cgb_hwio_enabled
            || !self.oam_dma_active
            || self.oam_dma_index == 0
            || address >= 0xFE00
        {
            return None;
        }
        let next = self.oam_dma_src.wrapping_add(self.oam_dma_index as u16);
        if address == next || (next >= 0xE000 && next & !0x2000 == address) {
            return None;
        }
        let on_vram_bus = |a: u16| (0x8000..0xA000).contains(&a);
        (on_vram_bus(address) == on_vram_bus(next)).then(|| next.wrapping_sub(1))
    }

    fn cpu_bus_read(&self, address: u16) -> u8 {
        match self.oam_dma_conflict(address) {
            Some(dma_addr) => self.oam_dma_read_source(dma_addr),
            None => self.read(address),
        }
    }

    fn cpu_bus_write(&mut self, address: u16, value: u8) {
        match self.oam_dma_conflict(address) {
            // Origem em SRAM/WRAM: a escrita se perde e corrompe o byte recém-copiado
            Some(dma_addr) if dma_addr >= 0xA000 => {
                self.ppu.oam[self.oam_dma_index as usize - 1] &= value;
            }
            // Origem em ROM/VRAM: a escrita vai para o endereço que o DMA leu
            Some(dma_addr) => self.write(dma_addr, value),
            None => self.write(address, value),
        }
    }

    /// Lê um byte da fonte do DMA sem causar efeitos colaterais extras.
    fn oam_dma_read_source(&self, addr: u16) -> u8 {
        match addr {
            0x0000..=0x7FFF => self.mbc.read_rom(addr),
            0x8000..=0x9FFF => self.ppu.read_vram(addr),
            0xA000..=0xBFFF => self.mbc.read_ram(addr),
            0xC000..=0xFDFF => self.wram[self.wram_index(addr)],
            0xFE00..=0xFFFF => {
                let base = addr - 0x2000;
                self.wram[self.wram_index(base)]
            }
        }
    }

    fn start_hdma(&mut self, value: u8) {
        if self.hdma_active {
            if value & 0x80 == 0 {
                self.hdma_active = false;
                self.hdma_status = 0x80 | (self.hdma_remaining - 1);
            }
            return;
        }
        self.hdma_source = u16::from_be_bytes([self.hdma_regs[0], self.hdma_regs[1] & 0xF0]);
        self.hdma_dest =
            0x8000 | (((self.hdma_regs[2] & 0x1F) as u16) << 8) | (self.hdma_regs[3] & 0xF0) as u16;
        self.hdma_remaining = (value & 0x7F) + 1;
        self.hdma_active = value & 0x80 != 0 && self.lcd_on();
        self.hdma_status = self.hdma_remaining - 1;
        if !self.hdma_active {
            while self.hdma_remaining != 0 && self.hdma_dest < 0xA000 {
                self.transfer_hdma_block();
            }
        }
    }

    fn transfer_hdma_block(&mut self) {
        // shortcut: copia o bloco inteiro no início do HBlank; detalhar arbitragem por byte se ROMs de timing exigirem.
        for offset in 0..16 {
            let src = self.hdma_source.wrapping_add(offset);
            let value = if src < 0x8000 || (0xA000..0xE000).contains(&src) {
                self.oam_dma_read_source(src)
            } else {
                0xFF
            };
            let dest = self.hdma_dest + offset;
            if self.vbk == 0 {
                self.ppu.write_vram(dest, value);
            } else {
                self.ppu.write_vram_bank1(dest, value);
            }
        }
        self.hdma_source = self.hdma_source.wrapping_add(16);
        self.hdma_dest += 16;
        self.hdma_remaining -= 1;
        self.hdma_stall_cycles += if self.cgb_speed { 64 } else { 32 };
        if self.hdma_remaining == 0 || self.hdma_dest >= 0xA000 {
            self.hdma_active = false;
            self.hdma_status = 0xFF;
        } else {
            self.hdma_status = self.hdma_remaining - 1;
        }
    }

    /// Avança OAM DMA consumindo `cycles` da CPU.
    fn step_oam_dma(&mut self, cycles: u32) {
        let mut pending_ready = false;
        if self.oam_dma_pending_src.is_some() {
            self.oam_dma_pending_cycles = self.oam_dma_pending_cycles.saturating_add(cycles);
            if self.oam_dma_pending_cycles >= 8 {
                pending_ready = true;
            }
        }

        if self.oam_dma_finishing {
            self.oam_dma_cycles = self.oam_dma_cycles.saturating_add(cycles);
            if self.oam_dma_cycles >= 8 {
                self.oam_dma_cycles = 0;
                self.oam_dma_finishing = false;
            }
            if pending_ready {
                self.activate_pending_oam_dma();
            }
            return;
        }
        if !self.oam_dma_active {
            if pending_ready {
                self.activate_pending_oam_dma();
            }
            return;
        }
        if pending_ready {
            self.activate_pending_oam_dma();
        }
        self.oam_dma_block_delay = self.oam_dma_block_delay.saturating_sub(cycles);
        self.oam_dma_cycles = self.oam_dma_cycles.saturating_add(cycles);
        while self.oam_dma_cycles >= 4 && self.oam_dma_index < 160 {
            self.oam_dma_cycles -= 4;
            let src_addr = self.oam_dma_src.wrapping_add(self.oam_dma_index as u16);
            let val = self.oam_dma_read_source(src_addr);
            let dst_addr = 0xFE00u16 + self.oam_dma_index as u16;
            self.ppu.write_oam(dst_addr, val);
            self.oam_dma_index = self.oam_dma_index.wrapping_add(1);
        }
        if self.oam_dma_index >= 160 {
            self.oam_dma_active = false;
            self.oam_dma_cycles = 0;
            self.oam_dma_finishing = true;
            self.oam_dma_block_delay = 0;
        }
    }

    fn activate_pending_oam_dma(&mut self) {
        if let Some(src) = self.oam_dma_pending_src.take() {
            self.oam_dma_src = src;
            self.oam_dma_index = 0;
            self.oam_dma_cycles = 0;
            self.oam_dma_active = true;
            self.oam_dma_finishing = false;
            self.oam_dma_block_delay = 0;
            self.oam_dma_pending_cycles = 0;
        }
    }

    pub fn tick(&mut self, cycles: u32) {
        self.step_oam_dma(cycles);
        self.step_serial_transfer(cycles);

        let video_cycles = if self.cgb_speed {
            let total = self.video_cycle_remainder + cycles;
            self.video_cycle_remainder = total % 2;
            total / 2
        } else {
            self.video_cycle_remainder = 0;
            cycles
        };

        // Timer otimizado - processa cycles em bulk
        let (new_tima, new_if, events) =
            self.timer
                .tick(cycles, self.tima, self.tac, self.if_, self.cgb_speed);
        self.tima = new_tima;
        self.if_ = new_if;

        // Processa eventos do DIV para o APU (frame sequencer 512Hz)
        if events.apu_div_event {
            self.apu.div_event();
        }
        if events.apu_div_secondary {
            self.apu.div_secondary_event();
        }

        self.apu.tick_t_cycles(video_cycles);

        // APU channel timers - otimizado para processar múltiplos M-cycles de uma vez
        let m_cycles = (self.apu_mcycle_remainder + video_cycles) / 4;
        self.apu_mcycle_remainder = (self.apu_mcycle_remainder + video_cycles) % 4;
        if m_cycles > 0 {
            // Chama tick_m_cycle apenas uma vez com o número de M-cycles
            // Se tick_m_cycle não suporta múltiplos cycles, mantém o loop mas otimizado
            for _ in 0..m_cycles {
                self.apu.tick_m_cycle();
            }
        }

        let previous_ly = self.ppu.ly;
        let previous_mode = self.ppu.mode;
        self.ppu.step(video_cycles, &mut self.if_);
        if self.hdma_active && previous_mode != 0 && self.ppu.mode == 0 && self.ppu.ly < 144 {
            self.transfer_hdma_block();
        }
        if previous_ly == 143 && self.ppu.ly == 144 {
            if let Some(sgb) = &mut self.sgb {
                sgb.on_frame(&self.ppu.framebuffer);
            }
        }
    }

    /// Avança com a CPU em HALT ou travada: não há instrução para a pausa do HDMA atrasar
    pub(crate) fn tick_cpu_stopped(&mut self, cycles: u32) {
        self.tick(cycles);
        self.hdma_stall_cycles = 0;
    }

    #[inline]
    fn consume_cpu_cycles(&mut self, cycles: u32) {
        if cycles == 0 {
            return;
        }
        self.tick(cycles);
        self.cpu_cycle_log = self.cpu_cycle_log.saturating_add(cycles);
        while self.hdma_stall_cycles != 0 {
            let mut stalled = std::mem::take(&mut self.hdma_stall_cycles);
            self.cpu_cycle_log = self.cpu_cycle_log.saturating_add(stalled);
            while stalled != 0 {
                let step = stalled.min(4);
                self.tick(step);
                stalled -= step;
            }
        }
    }

    #[inline]
    pub fn cpu_read(&mut self, address: u16) -> u8 {
        // Leituras em todo o espaço de endereços da OAM, incluindo a janela
        // inutilizável $FEA0-$FEFF, ainda disparam o OAM bug no modo 2.
        if Self::is_oam_range(address) {
            if self.lcd_on() && self.ppu.mode == 2 {
                self.ppu.trigger_oam_bug_read();
            }
        }
        if (0xFF30..=0xFF3F).contains(&address) {
            self.tick(2);
            let value = self.apu.read_wave_ram_cpu(address);
            self.tick(2);
            self.cpu_cycle_log = self.cpu_cycle_log.saturating_add(4);
            return value;
        }

        let value = self.cpu_bus_read(address);
        self.consume_cpu_cycles(4);
        value
    }

    #[inline]
    pub fn cpu_read_no_oam_bug(&mut self, address: u16) -> u8 {
        let value = self.cpu_bus_read(address);
        self.consume_cpu_cycles(4);
        value
    }

    #[inline]
    pub fn cpu_write(&mut self, address: u16, value: u8) {
        // Escritas em todo o espaço de endereços da OAM, incluindo a janela
        // inutilizável $FEA0-$FEFF, ainda disparam o OAM bug no modo 2.
        if Self::is_oam_range(address) {
            if self.lcd_on() && self.ppu.mode == 2 {
                self.ppu.trigger_oam_bug_write();
            }
        }
        if address == 0xFF1E {
            self.tick(2);
            self.apu.write_register(address, value);
            self.tick(2);
            self.cpu_cycle_log = self.cpu_cycle_log.saturating_add(4);
            return;
        }

        if (0xFF30..=0xFF3F).contains(&address) {
            self.tick(2);
            self.apu.write_wave_ram_cpu(address, value);
            self.tick(2);
            self.cpu_cycle_log = self.cpu_cycle_log.saturating_add(4);
            return;
        }

        self.cpu_bus_write(address, value);
        self.consume_cpu_cycles(4);
    }

    #[inline]
    pub fn cpu_idle(&mut self, cycles: u32) {
        self.consume_cpu_cycles(cycles);
    }

    #[inline]
    pub fn reset_cpu_cycle_log(&mut self) {
        self.cpu_cycle_log = 0;
    }

    #[inline]
    pub fn take_cpu_cycle_log(&mut self) -> u32 {
        let taken = self.cpu_cycle_log;
        self.cpu_cycle_log = 0;
        taken
    }

    // ========== OAM CORRUPTION BUG ==========

    /// Verifica se um endereço está no range OAM ($FE00-$FEFF)
    #[inline]
    fn is_oam_range(addr: u16) -> bool {
        (0xFE00..=0xFEFF).contains(&addr)
    }

    /// Chamado quando INC rr ou DEC rr é executado com rr no range OAM
    pub fn oam_bug_inc_dec(&mut self, reg_value: u16) {
        if Self::is_oam_range(reg_value) {
            self.ppu.trigger_oam_bug_write();
        }
    }

    /// Chamado quando LD A,[HLI] ou LD A,[HLD] é executado com HL no range OAM
    pub fn oam_bug_read_inc_dec(&mut self, hl_value: u16) {
        if Self::is_oam_range(hl_value) {
            self.ppu.trigger_oam_bug_read_inc_dec();
        }
    }

    // ========== SERIAL PORT ==========

    /// Inicia uma transferência serial
    /// Chamado quando bit 7 de SC (FF02) é setado para 1
    fn start_serial_transfer(&mut self) {
        // Só inicia se estiver em modo internal clock (master)
        // Em modo external clock (slave), a transferência é controlada externamente
        if self.serial_clock_source {
            self.serial_transfer_active = true;
            self.serial_transfer_cycles = (self.timer.get_div_counter() & 0x01FF) as u32;
            // Guarda o byte que será transmitido
            self.serial_last_transmitted = self.serial_sb;
        }
    }

    /// Avança a transferência serial
    /// Internal clock: 8192 Hz = 512 ciclos de CPU por bit = 4096 ciclos por byte
    /// External clock: aguarda sinal externo (não implementado ainda)
    fn step_serial_transfer(&mut self, cycles: u32) {
        if !self.serial_transfer_active {
            return;
        }

        // Só processa se estiver em modo internal clock (master)
        if !self.serial_clock_source {
            // Em modo external clock (slave), a transferência é controlada externamente
            // Por enquanto, não implementamos comunicação real entre consoles
            return;
        }

        // Internal clock: 8192 Hz = 512 ciclos por bit = 4096 ciclos por byte completo
        const SERIAL_CYCLES_PER_BYTE: u32 = 4096; // 8 bits * 512 ciclos por bit

        self.serial_transfer_cycles = self.serial_transfer_cycles.saturating_add(cycles);

        if self.serial_transfer_cycles >= SERIAL_CYCLES_PER_BYTE {
            // Transferência completa
            self.complete_serial_transfer();
        }
    }

    /// Completa a transferência serial e dispara interrupção
    fn complete_serial_transfer(&mut self) {
        // Reset do bit 7 (Transfer Start Flag)
        self.serial_sc &= !0x80;
        self.serial_transfer_active = false;
        self.serial_transfer_cycles = 0;

        // Captura o byte transmitido no buffer antes que o ROM possa limpar IF
        self.serial_output_buffer.push(self.serial_last_transmitted);

        // SB recebe 0xFF (nenhum byte recebido, sem cabo serial)
        self.serial_sb = 0xFF;

        // Dispara interrupção serial (bit 3 do IF)
        self.if_ |= 0x08;
    }
}
