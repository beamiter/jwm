use std::{env, path::PathBuf};
fn main() {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let result = (|| {
        if args.len() != 4 {
            return Err("usage: copy_throughput <baseline|reversible> <SOURCE_FILE> <DESTINATION_DIRECTORY> <STATE_DIRECTORY>".to_owned());
        }
        let reversible = match args[0].to_str() {
            Some("baseline") => false,
            Some("reversible") => true,
            _ => return Err("arm must be baseline or reversible".to_owned()),
        };
        jwm_file_ops::copy_benchmark::run(
            reversible,
            &std::path::absolute(PathBuf::from(&args[1])).map_err(|error| error.to_string())?,
            &std::path::absolute(PathBuf::from(&args[2])).map_err(|error| error.to_string())?,
            &std::path::absolute(PathBuf::from(&args[3])).map_err(|error| error.to_string())?,
        )
        .map_err(|error| error.to_string())
    })();
    match result {
        Ok(timing) => println!("{}", timing.json()),
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    }
}
