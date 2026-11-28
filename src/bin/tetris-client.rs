use clap::{Parser, Subcommand};
use std::error::Error;
use std::path::PathBuf;

use p5_tetris::bot::{GoodBot, BadBot, MultiPlayerBot};
use p5_tetris::client::Client;
use p5_tetris::resources::Resources;

#[derive(Parser)]
struct Cli {
    #[arg(long)]
    server: String,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Register {
        #[arg(long)]
        username: String,
    },

    Leaderboard,

    Matchmake {
        #[arg(long)]
        username: String,

        #[arg(long)]
        resources: PathBuf,

        #[arg(long, default_value = "good-bot")]
        bot: String,
    },
}

fn main() -> Result<(), Box<dyn Error>> {
    let args = Cli::parse();

    let mut client = Client::connect(&args.server)?;

    match args.command {
        Command::Register { username } => {
            client.register(&username)?;
            println!("OK");
        }

        Command::Leaderboard => {
            let entries = client.leaderboard()?;

            println!("LEADERBOARD {}", entries.len());

            for entry in entries {
                println!("{entry}");
            }
        }

        Command::Matchmake {
            username,
            resources,
            bot,
        } => {
            let mut resources = Resources::load(&resources)?;

            let connection = client.matchmake(&username)?;

            let result = match bot.as_str() {
                "good-bot" => {
                    connection.play(
                        <GoodBot as MultiPlayerBot>::new(),
                        &mut resources,
                    )?
                }

                "bad-bot" => {
                    connection.play(
                        <BadBot as MultiPlayerBot>::new(),
                        &mut resources,
                    )?
                }

                _ => return Err("Invalid bot name".into()),
            };

            println!("{result:?}");
        }
    }

    Ok(())
}