use super::MBC;

pub struct MBC5 {
    rom: Vec<u8>,
    ram: Vec<u8>,
    ram_enabled: bool,
    rom_bank: u16,
    ram_bank: u8,
}

impl MBC5 {
    pub fn new(rom: Vec<u8>, ram_size: usize) -> Self {
        Self {
            rom,
            ram: vec![0; ram_size],
            ram_enabled: false,
            rom_bank: 1,
            ram_bank: 0,
        }
    }

    fn rom_bank_count(&self) -> usize {
        (self.rom.len() / 0x4000).max(1)
    }
}

impl MBC for MBC5 {
    fn ram(&self) -> &[u8] {
        &self.ram
    }

    fn read_rom(&self, address: u16) -> u8 {
        match address {
            0x0000..=0x3FFF => self.rom.get(address as usize).copied().unwrap_or(0xFF),
            0x4000..=0x7FFF => {
                // MBC5 permite banco 0 em 0x4000–0x7FFF (diferente do MBC3)
                let bank = self.rom_bank as usize % self.rom_bank_count();
                let idx = bank * 0x4000 + ((address - 0x4000) as usize);
                self.rom.get(idx).copied().unwrap_or(0xFF)
            }
            _ => 0xFF,
        }
    }

    fn write_register(&mut self, address: u16, value: u8) {
        match address {
            0x0000..=0x1FFF => self.ram_enabled = (value & 0x0F) == 0x0A,
            0x2000..=0x2FFF => self.rom_bank = (self.rom_bank & 0x100) | value as u16,
            0x3000..=0x3FFF => {
                self.rom_bank = (self.rom_bank & 0xFF) | (((value & 0x01) as u16) << 8)
            }
            0x4000..=0x5FFF => {
                // Nos cartuchos com rumble, o bit 3 controla o motor.
                let rumble = matches!(self.rom.get(0x147), Some(0x1C..=0x1E));
                self.ram_bank = value & if rumble { 0x07 } else { 0x0F };
            }
            _ => {}
        }
    }
    fn read_ram(&self, address: u16) -> u8 {
        if !self.ram_enabled {
            return 0xFF;
        }
        let bank = self.ram_bank as usize;
        let idx = bank * 0x2000 + ((address - 0xA000) as usize);
        self.ram.get(idx).copied().unwrap_or(0xFF)
    }
    fn write_ram(&mut self, address: u16, value: u8) {
        if !self.ram_enabled {
            return;
        }
        let bank = self.ram_bank as usize;
        let idx = bank * 0x2000 + ((address - 0xA000) as usize);
        if idx < self.ram.len() {
            self.ram[idx] = value;
        }
    }
    fn save_ram(&self) -> Option<Vec<u8>> {
        super::battery_save(&self.rom, &self.ram)
    }
    fn load_ram(&mut self, data: &[u8]) -> Result<(), String> {
        super::load_exact(&self.rom, &mut self.ram, data)
    }
}
