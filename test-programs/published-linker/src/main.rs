// published-linker <elf> <latest|revive> <optimize: true|false> <strip: true|false> <output>

use polkavm_linker::{program_from_elf, Config, TargetInstructionSet};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let [_, elf, instruction_set, optimize, strip, output] = &args[..] else {
        panic!("five arguments expected");
    };
    let mut config = Config::default();
    config.set_optimize(optimize.parse().unwrap());
    config.set_strip(strip.parse().unwrap());
    let instruction_set = match instruction_set.as_str() {
        "latest" => TargetInstructionSet::Latest,
        "revive" => TargetInstructionSet::ReviveV1,
        other => panic!("unknown instruction set {other}"),
    };
    let elf = std::fs::read(elf).unwrap();
    let program = program_from_elf(config, instruction_set, &elf).expect("link");
    std::fs::write(output, program).unwrap();
}
