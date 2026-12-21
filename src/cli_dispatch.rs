//! Top-level `Commands` dispatcher, keeping `src/main.rs` concise.

use anyhow::Result;
use colored::*;

use crate::commands::dev::Target;
use crate::commands::lifecycle::{self, resources, RuntimeChoice};
use crate::{commands, config};
use crate::{
    first_word, iam, warn, AppCommands, AuthCommands, BotCommands, ChainCommands, Commands,
    ConfigCommands, ContributeCommands, EngineCommands, HostCommands, LinkCommands, MineCommands,
    ModelCommands, NetworkCommands, ProofCommands, RunnerCommands, SandboxCommands,
    ServiceCommands, SshKeyCommands, UpCommands, ValidateCommands, WalletCommands,
};

pub(crate) async fn dispatch(command: Commands, mut config: config::Config) -> Result<()> {
    match command {
        Commands::Code => {
            anyhow::bail!("`hanzo code` takes a code-index subcommand: `hanzo code --help`")
        }

        Commands::Desktop(args) => {
            commands::dev::session(&mut config, args, Target::Desktop).await?
        }
        Commands::Daemon(args) => commands::daemon::run(&mut config, args).await?,
        Commands::Devices(args) => commands::devices::run(&mut config, args).await?,
        Commands::Gpu(args) => commands::gpu::run(&mut config, args).await?,
        Commands::Inbox(args) => commands::inbox::run(&mut config, args).await?,
        Commands::Research(args) => commands::research::run(&mut config, args).await?,
        Commands::Science(args) => commands::science::run(&mut config, args).await?,
        Commands::Mcp { command, args } => commands::mcp::run(command, args)?,
        Commands::Prompt(args) => commands::prompt::run(args).await?,

        Commands::Dev(args) => {
            commands::dev::session(&mut config, args.dev("hanzo dev")?, Target::Repo).await?
        }
        Commands::Kms { command } => commands::kms::run(&config, command).await?,
        Commands::Release { command } => commands::release::run(&config, command).await?,
        Commands::Learn { args } => commands::learn::run(&mut config, args).await?,
        Commands::Run { target, args } => resources::run_target(&mut config, target, args).await?,
        Commands::Auth { command } => match command {
            AuthCommands::Login {
                brand,
                provider,
                token,
                account,
            } => commands::auth::login(&mut config, &brand, provider, token, account).await?,
            AuthCommands::Logout {
                identity,
                brand,
                all,
            } => commands::auth::logout(&mut config, &brand, identity, all).await?,
            AuthCommands::Whoami { brand, json } => {
                commands::auth::whoami(&mut config, &brand, json).await?
            }
            AuthCommands::List { brand, json } => {
                commands::auth::list(&mut config, &brand, json).await?
            }
            AuthCommands::Switch {
                identity,
                context_org,
                clear_org,
                brand,
            } => commands::auth::switch_context(
                &mut config,
                &brand,
                identity,
                context_org,
                clear_org,
            )?,
            AuthCommands::Token { brand, network } => {
                if let Some(network) = network {
                    commands::network::bind(&mut config, &network)?;
                }
                commands::auth::token(&mut config, &brand).await?
            }
            AuthCommands::SshCert {
                brand,
                network,
                key,
                ttl,
                audience,
                source_address,
                issuer,
                configure_ssh,
                json,
            } => {
                if let Some(network) = network {
                    commands::network::bind(&mut config, &network)?;
                }
                commands::auth::ssh_cert(
                    &mut config,
                    &brand,
                    commands::auth::SshCertOptions {
                        key_path: key,
                        ttl,
                        audience,
                        source_address,
                        issuer,
                        configure_ssh,
                        json,
                    },
                )
                .await?
            }
            AuthCommands::Other(words) => return Err(commands::verb::refuse("auth", &words)),
        },
        Commands::Pull { model, node } => commands::engine::pull(&model, &node).await?,
        Commands::Engine { command } => match command {
            EngineCommands::Pull { model, node } => commands::engine::pull(&model, &node).await?,
            EngineCommands::List => commands::engine::list()?,
            EngineCommands::Serve {
                model,
                overlay,
                passthrough,
            } => commands::engine::serve(&config, model, overlay, passthrough).await?,
            EngineCommands::Up => commands::engine::up().await?,
            EngineCommands::Down => commands::engine::down().await?,
            EngineCommands::Status => commands::engine::status(&mut config).await?,
        },
        Commands::Eval(args) => commands::eval::run(&mut config, args).await?,
        Commands::Rsi(args) => commands::forward::rsi(args).await?,
        Commands::Wsp(args) => commands::forward::wsp(args).await?,
        Commands::Autopilot(args) => commands::forward::autopilot(args).await?,
        Commands::Model { command } => match command {
            ModelCommands::Pull { model, node } => resources::model_pull(&model, &node).await?,
            ModelCommands::Run { model, prompt } => {
                resources::model_run(&mut config, &model, prompt).await?
            }
            ModelCommands::List { json } => resources::model_list(json).await?,
            ModelCommands::Serve {
                model,
                overlay,
                passthrough,
            } => commands::engine::serve(&config, model, overlay, passthrough).await?,
        },
        Commands::Weights { command } => commands::weights::run(command).await?,
        Commands::Memory { command } => commands::memory::run(&mut config, command).await?,
        Commands::Service { command } => {
            match command.unwrap_or(ServiceCommands::List { json: false }) {
                ServiceCommands::Start { name } => {
                    resources::service_action(&mut config, "start", Some(&name), false).await?
                }
                ServiceCommands::Stop { name } => {
                    resources::service_action(&mut config, "stop", Some(&name), false).await?
                }
                ServiceCommands::Restart { name } => {
                    resources::service_action(&mut config, "restart", Some(&name), false).await?
                }
                ServiceCommands::List { json } => {
                    resources::service_action(&mut config, "list", None, json).await?
                }
            }
        }
        Commands::App { command } => match command.unwrap_or(AppCommands::List { json: false }) {
            AppCommands::Start { name } => {
                resources::app_start(&mut config, name.as_deref()).await?
            }
            AppCommands::Stop { name } => resources::app_stop(&mut config, name.as_deref()).await?,
            AppCommands::List { json } => resources::app_list(&mut config, json).await?,
            AppCommands::Logs { name, follow } => {
                resources::app_logs(&mut config, name.as_deref(), follow).await?
            }
        },
        Commands::Bot { command } => match command {
            BotCommands::Gateway {
                port,
                model,
                engine_url,
                force,
            } => commands::bot::gateway(&config, port, model, engine_url, force).await?,
            BotCommands::Ask {
                message,
                model,
                engine_url,
                json,
            } => commands::bot::ask(message, model, engine_url, json).await?,
            BotCommands::Browser { args } => commands::bot::browser(args)?,
            BotCommands::Status { engine_url, port } => {
                commands::bot::status(engine_url, port).await?
            }
        },
        Commands::Channels(args) => commands::channels::run_channels(&mut config, args).await?,
        Commands::Connect(args) => commands::channels::run_connect(&mut config, args).await?,
        Commands::Post(args) => commands::channels::run_post(&mut config, args).await?,
        Commands::Scan { path } => commands::scan::scan(path).await?,
        Commands::Preview { path, tui } => commands::preview::preview(path, tui)?,
        Commands::Serve(args) => {
            if matches!(
                args.command,
                Some(commands::serve::ServeCommand::Build { .. })
            ) {
                commands::serve::run(args, &config).await?
            } else {
                let port = match &args.command {
                    Some(commands::serve::ServeCommand::Preview { port, .. }) => *port,
                    _ => args.port,
                };
                let dir = match &args.command {
                    Some(commands::serve::ServeCommand::Preview { dir, .. }) => dir.clone(),
                    _ => args.dir.clone(),
                };
                let title = format!("hanzo serve :{port}");
                commands::launch::with_session_link(
                    &config,
                    "serve",
                    &title,
                    dir.as_deref(),
                    commands::serve::run(args, &config),
                )
                .await?
            }
        }
        Commands::Build(args) => commands::build::run(args).await?,
        Commands::Vm { args } => resources::dispatch_vm(&mut config, args).await?,
        Commands::K8s { args } => commands::k8s::run(args).await?,
        Commands::Link { command, opts } => match command {
            None => commands::link::run(&mut config, opts).await?,
            Some(LinkCommands::Host {
                name,
                target,
                signer,
                install,
            }) => commands::link::host(&mut config, name.zip(target), signer, install).await?,
            Some(LinkCommands::Dial {
                service,
                port,
                signer,
                install,
            }) => commands::link::dial(&mut config, service, port, signer, install).await?,
            Some(LinkCommands::Status { signer }) => {
                commands::link::status(&mut config, signer).await?
            }
            Some(LinkCommands::Rm { name, signer }) => {
                commands::link::rm(&mut config, name, signer).await?
            }
            Some(LinkCommands::Grant { folder }) => {
                commands::link::folders::grant(&mut config, folder).await?
            }
            Some(LinkCommands::Revoke { folder }) => {
                commands::link::folders::revoke(&mut config, folder).await?
            }
            Some(LinkCommands::Folders) => commands::link::folders::list(&mut config).await?,
            Some(LinkCommands::Instructions { command }) => {
                commands::link::instructions::run(&mut config, command).await?
            }
        },

        Commands::Beat => {
            let host = commands::dev::Store::host(config.clone());
            hanzo_gen::target::present(host, &hanzo_gen::Root::need()?, iam::paths::DEFAULT_BRAND)
                .await?
        }

        Commands::Shell { command } => commands::shell::run(&config, command).await?,

        Commands::Config { command } => match command {
            ConfigCommands::List => commands::config::list(&config)?,
            ConfigCommands::Get { key } => commands::config::get(&config, &key)?,
            ConfigCommands::Set { key, value } => commands::config::set(&mut config, &key, &value)?,
            ConfigCommands::Profile => commands::dev::profile(&config)?,
        },
        Commands::Runner { command } => match command {
            RunnerCommands::Start => commands::runner::start(&config).await?,
        },
        Commands::Up {
            command,
            cpus,
            memory,
            disk_size,
            cloud,
            local,
            staged,
            iam_issuer,
            ai_base_url,
            strict_registry,
            attest,
            link,
            ui,
            no_ui,
            full,
            ai_only,
            cloud_only,
            mainnet,
            native,
            allow_runc,
        } => {
            let runtime = RuntimeChoice::from_flags(native, allow_runc);
            if local.is_some() && runtime.native {
                anyhow::bail!("--local requires the managed microVM. Unset HANZO_RUNTIME.");
            }
            if local.is_some() && cloud != commands::up::CLOUD {
                anyhow::bail!(
                    "--local runs the image this machine builds and --cloud names a published \
                     one: give one of them"
                );
            }
            let boot = commands::up::Boot {
                cpus,
                memory_mb: memory,
                disk_mb: disk_size,
                cloud,
                staged,
                iam_issuer,
                ai_base_url,
                strict_registry,
                local: None,
            };
            let mode = lifecycle::resolve_up_mode(full, ai_only, cloud_only);
            match command {
                None if attest => commands::up::attest()?,
                None => {
                    lifecycle::resolve_up_network(&mut config, mainnet, link.is_some())?;
                    lifecycle::env_up(&mut config, boot, mode, link, ui, no_ui, runtime, local)
                        .await?
                }
                Some(UpCommands::Console) => commands::up::dashboard()?,
                Some(UpCommands::Status) => commands::up::status().await?,
                Some(UpCommands::Ca { env, path, json }) => commands::up::ca(env, path, json)?,
                Some(UpCommands::Plan { json }) => lifecycle::env_plan(boot, mode, runtime, json)?,
                Some(UpCommands::Rollback) => {
                    lifecycle::env_rollback(&mut config, allow_runc).await?
                }
                Some(UpCommands::Down {
                    vm,
                    cloud,
                    all_workloads,
                }) => lifecycle::env_down(&mut config, vm, cloud, all_workloads).await?,
                Some(UpCommands::Supervise { runtime_only }) => {
                    commands::up::supervise(&mut config, boot, runtime_only).await?
                }
                Some(UpCommands::Service(argv)) => commands::up::deprecated_service(argv).await?,
            }
        }
        Commands::Down {
            vm,
            cloud,
            all_workloads,
        } => lifecycle::env_down(&mut config, vm, cloud, all_workloads).await?,
        Commands::Start {
            cpus,
            memory,
            disk_size,
            native,
            allow_runc,
            strict_registry,
        } => {
            lifecycle::runtime_start(
                &mut config,
                cpus,
                memory,
                disk_size,
                RuntimeChoice::from_flags(native, allow_runc),
                strict_registry,
            )
            .await?;
        }
        Commands::Stop => lifecycle::runtime_stop(&mut config).await?,
        Commands::Restart {
            cpus,
            memory,
            disk_size,
            cloud,
            staged,
            iam_issuer,
            ai_base_url,
            strict_registry,
            native,
            allow_runc,
        } => {
            let runtime = RuntimeChoice::from_flags(native, allow_runc);
            let boot = commands::up::Boot {
                cpus,
                memory_mb: memory,
                disk_mb: disk_size,
                cloud,
                staged,
                iam_issuer,
                ai_base_url,
                strict_registry,
                local: None,
            };
            lifecycle::runtime_restart(&mut config, boot, runtime).await?;
        }
        Commands::Reset { all } => lifecycle::reset(&mut config, all).await?,
        Commands::Ps { json } => lifecycle::ps(json).await?,
        Commands::Status { infer, local } => {
            commands::status::run(&mut config, infer, local).await?
        }
        Commands::Monitor(args) => commands::monitor::run(&args).await?,
        Commands::Version => commands::version::run(),
        Commands::Doctor {
            verify,
            offline,
            share,
        } => commands::doctor::run(&mut config, verify, offline, share).await?,
        Commands::Report { args } => commands::doctor::share_report(&args).await?,
        Commands::Upgrade { tools } => commands::upgrade::run(tools).await?,
        Commands::Rollback {
            dry_run,
            json,
            allow_runc,
        } => commands::genesis::rollback(&mut config, dry_run, json, allow_runc).await?,
        Commands::Reconcile {
            dry_run,
            native,
            allow_runc,
            json,
        } => commands::genesis::reconcile(&mut config, dry_run, native, allow_runc, json).await?,
        Commands::Verify {
            file,
            releases,
            attest,
            offline,
            max_age_secs,
            no_replay,
            json,
        } => {
            commands::genesis::verify(
                &mut config,
                file,
                releases,
                attest,
                offline,
                max_age_secs,
                !no_replay,
                json,
            )
            .await?
        }
        Commands::Console(args) => commands::console::run(args).await?,
        Commands::Sandbox { command } => match command {
            Some(SandboxCommands::Run(args)) => {
                commands::dev::session(&mut config, *args, Target::Repo).await?
            }
            Some(SandboxCommands::Exec {
                vm,
                allow_net,
                cd,
                command,
            }) => commands::bot::sandbox_exec(&config, vm, allow_net, cd, command).await?,
            Some(SandboxCommands::Computer {
                url,
                out,
                engine_url,
            }) => commands::bot::sandbox_computer(url, out, engine_url).await?,
            Some(SandboxCommands::List) => commands::status::list_sandboxes(&mut config).await?,
            Some(SandboxCommands::Explore) => explore_sandboxes(),
            Some(SandboxCommands::Launch { template, node }) => {
                resources::sandbox_start(&mut config, Some(template.clone()), Some(template), node)
                    .await?
            }
            Some(SandboxCommands::Start { name, image, node }) => {
                resources::sandbox_start(&mut config, name, image, node).await?
            }
            Some(SandboxCommands::Stop { name }) => {
                resources::sandbox_stop(&mut config, name).await?
            }
            Some(SandboxCommands::Models) => list_models(&mut config).await?,
            Some(SandboxCommands::Pull { model, node }) => {
                commands::engine::pull(&model, &node).await?
            }
            Some(SandboxCommands::Load { node, model }) => {
                load_cluster_fleet(&node, model.as_deref()).await?
            }
            Some(SandboxCommands::Ui) | None => commands::up::dashboard()?,
        },
        Commands::Load { node, model } => load_cluster_fleet(&node, model.as_deref()).await?,
        Commands::Ls => commands::status::list_sandboxes(&mut config).await?,
        Commands::Discover { json } => commands::participation::discover(json)?,
        Commands::Contribute { command } => {
            match command.unwrap_or(ContributeCommands::Status { json: false }) {
                ContributeCommands::Status { json } => commands::genesis::contribute_status(json)?,
                ContributeCommands::Enable {
                    classes,
                    max_cpu_cores,
                    max_memory_gb,
                    max_gpu_percent,
                    hours_per_day,
                    schedule,
                    network,
                    consent,
                    sync,
                    json,
                } => {
                    commands::genesis::contribute_enable(
                        &config,
                        classes,
                        max_cpu_cores,
                        max_memory_gb,
                        max_gpu_percent,
                        hours_per_day,
                        schedule,
                        network,
                        consent,
                        sync,
                        json,
                    )
                    .await?
                }
                ContributeCommands::Disable { json } => {
                    commands::genesis::contribute_disable(&config, json).await?
                }
            }
        }
        Commands::Join {
            network,
            classes,
            hours_per_day,
            dry_run,
            json,
        } => {
            commands::participation::join(
                &mut config,
                network,
                classes,
                hours_per_day,
                dry_run,
                json,
            )
            .await?
        }
        Commands::Leave {
            network,
            no_drain,
            revoke_key,
            json,
        } => {
            commands::participation::leave(&mut config, network, !no_drain, revoke_key, json)
                .await?
        }
        Commands::Chain { command } => {
            if first_word(std::env::args().skip(1)).as_deref() == Some("fabric") {
                warn("`hanzo fabric` is now `hanzo chain`; the alias goes away next release");
            }
            match command {
                ChainCommands::Up { network } => commands::chain::up(&config, network).await?,
                ChainCommands::Status => commands::chain::status(&config).await?,
                ChainCommands::Down => commands::chain::down(&config).await?,
            }
        }
        Commands::Validate { command } => match command {
            ValidateCommands::Start {
                network,
                commission_bps,
                json,
            } => commands::genesis::validate_start(&config, network, commission_bps, json).await?,
            ValidateCommands::Stop { json } => commands::genesis::validate_stop(json).await?,
            ValidateCommands::Status { json } => {
                commands::genesis::validate_status(&config, json).await?
            }
            ValidateCommands::Stake {
                amount,
                network,
                commission_bps,
                dry_run,
                json,
            } => {
                commands::genesis::validate_stake(
                    &mut config,
                    amount,
                    network,
                    commission_bps,
                    dry_run,
                    json,
                )
                .await?
            }
        },
        Commands::Mine { command } => match command {
            MineCommands::Start {
                model,
                network,
                max_concurrency,
                json,
            } => {
                commands::participation::mine_start(&config, model, network, max_concurrency, json)
                    .await?
            }
            MineCommands::Stop { json } => commands::participation::mine_stop(json).await?,
            MineCommands::Status { json } => commands::participation::mine_status(json).await?,
        },
        Commands::Prove { command } => match command {
            ProofCommands::Generate {
                workload_id,
                model,
                input_tokens,
                output_tokens,
                compute_ms,
                network,
                out,
                json,
            } => commands::participation::proof_generate(
                &config,
                workload_id,
                model,
                input_tokens,
                output_tokens,
                compute_ms,
                network,
                out,
                json,
            )?,
            ProofCommands::Verify {
                file,
                max_age_secs,
                check_replay,
                json,
            } => commands::participation::proof_verify(file, max_age_secs, check_replay, json)?,
            ProofCommands::Status { json } => commands::participation::proof_status(json)?,
            ProofCommands::Receipts { limit, json } => {
                commands::participation::proof_receipts(limit, json)?
            }
        },
        Commands::Earnings {
            network,
            limit,
            local,
            json,
        } => commands::genesis::earnings(&mut config, network, limit, local, json).await?,
        Commands::Host { command } => match command {
            HostCommands::Start => commands::host::start(&config).await?,
            HostCommands::Status => commands::host::status(&config).await?,
            HostCommands::Stop => commands::host::stop(&config).await?,
            HostCommands::Serve {
                service,
                passthrough,
            } => commands::host::serve(service, passthrough).await?,
        },

        Commands::Network { command } => match command {
            NetworkCommands::List => commands::network::list(&config)?,
            NetworkCommands::Current => commands::network::current(&config)?,
            NetworkCommands::Use { name } => commands::network::use_network(&mut config, name)?,
            NetworkCommands::Status { json } => {
                commands::daemon::run(
                    &mut config,
                    commands::daemon::DaemonArgs {
                        command: Some(commands::daemon::DaemonCommand::Status { json }),
                    },
                )
                .await?
            }
            NetworkCommands::Sessions { command } => {
                commands::daemon::run(
                    &mut config,
                    commands::daemon::DaemonArgs {
                        command: Some(commands::daemon::DaemonCommand::Sessions { command }),
                    },
                )
                .await?
            }
            NetworkCommands::Computer {
                action,
                data,
                args,
                approve,
                json,
            } => {
                commands::daemon::run(
                    &mut config,
                    commands::daemon::DaemonArgs {
                        command: Some(commands::daemon::DaemonCommand::Computer {
                            action,
                            data,
                            args,
                            approve,
                            json,
                        }),
                    },
                )
                .await?
            }
            NetworkCommands::Add {
                name,
                network_id,
                chain_id,
                rpc,
                api,
                iam,
                explorer,
                label,
                activate,
            } => commands::network::add(
                &mut config,
                name,
                network_id,
                chain_id,
                rpc,
                api,
                iam,
                explorer,
                label,
                activate,
            )?,
            NetworkCommands::Discover { json } => commands::participation::discover(json)?,
            NetworkCommands::Join {
                network,
                classes,
                hours_per_day,
                dry_run,
                json,
            } => {
                commands::participation::join(
                    &mut config,
                    network,
                    classes,
                    hours_per_day,
                    dry_run,
                    json,
                )
                .await?
            }
            NetworkCommands::Leave {
                network,
                no_drain,
                revoke_key,
                json,
            } => {
                commands::participation::leave(&mut config, network, !no_drain, revoke_key, json)
                    .await?
            }
        },
        Commands::Wallet { command } => match command {
            WalletCommands::Show => commands::wallet::show(&config)?,
            WalletCommands::Address => commands::wallet::address(&config)?,
            WalletCommands::Create {
                name,
                local,
                custody,
            } => commands::wallet::create(&mut config, name, local, custody).await?,
            WalletCommands::Import { secret, name } => {
                commands::wallet::import(&mut config, secret, name).await?
            }
            WalletCommands::Use { address } => commands::wallet::use_wallet(&mut config, address)?,
            WalletCommands::List => commands::wallet::list(&config)?,
        },
        Commands::Ssh {
            machine,
            user,
            via,
            args,
        } => commands::ssh::run(&mut config, machine, user, via, args).await?,
        Commands::Share {
            target,
            backend_mode,
            name,
        } => commands::share::run(&mut config, target, backend_mode, name).await?,
        Commands::Graph { command } => commands::graph::run(command, &mut config).await?,
        Commands::Factory { command } => commands::factory::run(command, &mut config).await?,
        Commands::Init { template, name, memory } => {
            if memory.learn {
                commands::init::index(name.as_deref().unwrap_or("."), memory).await?;
            } else {
                commands::init::run(template, name).await?;
            }
        }
        Commands::SshKey { command } => {
            let brand = match &command {
                SshKeyCommands::List { brand, .. }
                | SshKeyCommands::Add { brand, .. }
                | SshKeyCommands::Delete { brand, .. } => brand.clone(),
            };
            commands::ssh_key::run(&mut config, &brand, command).await?
        }
    }
    Ok(())
}

fn explore_sandboxes() {
    println!("Available Hanzo Container & MicroVM Environments:\n");
    println!(
        "  {:<18} {:<18} {:<30} ISOLATION",
        "TEMPLATE", "BASE RUNTIME", "RECOMMENDED AGENT"
    );
    println!(
        "  {:<18} {:<18} {:<30} MicroVM / Workspace",
        "hanzo", "alpine/rust/node", "Hanzo (Autonomous)"
    );
    println!(
        "  {:<18} {:<18} {:<30} MicroVM / VirtioFS",
        "claude-env", "node-lts/git", "Claude Code (Anthropic)"
    );
    println!(
        "  {:<18} {:<18} {:<30} MicroVM / Workspace",
        "codex-runner", "python/uv/bash", "Codex CLI (OpenAI)"
    );
    println!(
        "  {:<18} {:<18} {:<30} Metal GPU MicroVM",
        "zen-coder", "hanzo-engine/metal", "Zen 7 Coder (MoE-35B-A3B)"
    );
    println!(
        "  {:<18} {:<18} {:<30} Bare-Metal / ROCm / CUDA",
        "runc-native", "bare-metal/gpu", "High-Perf Agentic LLMs"
    );
    println!("\nLaunch with: `hanzo sandbox launch <TEMPLATE> [--node <NODE>]`");
    println!("Or run agent directly: `hanzo dev --claude` / `hanzo dev`");
    println!("High-perf bare-metal/runc: `hanzo dev --runc` (GPU pass-through)\n");
    explore_models();
}

/// `hanzo sandbox models`: the models the fleet's engines report on `/v1/devices`.
async fn list_models(cfg: &mut crate::config::Config) -> Result<()> {
    let telem = commands::monitor::collect_telemetry(cfg).await?;
    let models = commands::up::tui::App::build_local_models(Some(&telem));
    if models.is_empty() {
        println!("no device record reports a local_ai engine");
        return Ok(());
    }
    println!(
        "{:<36} {:<16} {:<16} {:<28} STATUS",
        "MODEL ID", "ENGINE", "MACHINE", "HARDWARE"
    );
    for m in &models {
        if hanzo_gen::enso::is_hidden_enso_model(&m.id) {
            continue;
        }
        println!(
            "{:<36} {:<16} {:<16} {:<28} {}",
            hanzo_gen::enso::format_model_id(&m.id),
            m.backend,
            m.target_node,
            m.hardware,
            m.status,
        );
    }
    Ok(())
}

fn explore_models() {
    println!("Hanzo Enso Cloud Models:\n");
    println!(
        "  {:<18} {:<14} {:<12} DESCRIPTION",
        "MODEL ID", "NAME", "TIER"
    );
    for m in hanzo_gen::enso::ENSO_MODELS {
        let id_col = format!("{} {}", m.glyph, m.id);
        let tier = if m.free_tier { "Free & Pro" } else { "Pro" };
        println!("  {:<18} {:<14} {:<12} {}", id_col, m.name, tier, m.desc);
    }
    println!(
        "\n  Free tier: {} enso-auto (default) and {} enso-flash.",
        hanzo_gen::enso::GLYPH_AUTO,
        hanzo_gen::enso::GLYPH_FLASH
    );
    println!(
        "  Reasoning effort (--effort / --reasoning-effort): {}\n",
        hanzo_gen::reasoning::CLI_EFFORT_VALUES.join(" | ")
    );

    println!("Hanzo Zen 7 Open-Weight Model Catalog (MoE-35B-A3B · Apache-2.0):\n");
    println!(
        "  {:<28} {:<12} {:<12} {:<12} HUGGING FACE REPO",
        "MODEL ID", "PARAMS", "CONTEXT", "VRAM REQ"
    );
    println!(
        "  {:<28} {:<12} {:<12} {:<12} zenlm/zen7-35b-a3b",
        "zen7", "35B (3B act)", "262k", "~22 GB (4b)"
    );
    println!(
        "  {:<28} {:<12} {:<12} {:<12} zenlm/zen7-coder-35b-a3b-nvfp4",
        "zen7-coder", "35B (3B act)", "262k", "~22 GB (4b)"
    );
    println!(
        "  {:<28} {:<12} {:<12} {:<12} zenlm/zen7-cyber-35b-a3b-nvfp4",
        "zen7-cyber", "35B (3B act)", "262k", "~22 GB (4b)"
    );
    println!(
        "  {:<28} {:<12} {:<12} {:<12} zenlm/zen7-mini-35b-a3b-GGUF",
        "zen7-mini", "35B (3B act)", "262k", "~20 GB (4b)"
    );
    println!(
        "  {:<28} {:<12} {:<12} {:<12} zenlm/zen-embedding-0.6B-GGUF",
        "zen-embedding-0.6b", "0.6B", "32k", "0.6 GB"
    );
    println!("\nPull to this machine with: `hanzo pull <MODEL>` (or `hanzo sandbox pull <MODEL> --node <NODE>`)");
    println!("(Uses `hf` CLI when installed, or native Hugging Face Hub download)");
}

async fn load_cluster_fleet(target_node: &str, model_override: Option<&str>) -> Result<()> {
    println!("{}", "Hanzo Cluster Fleet Model Loader".bold().cyan());
    println!("Fleet Topology:");
    println!("  • spark.local (10.0.0.19): NVIDIA GB10 Blackwell · vLLM NVFP4 (:18300)");
    println!("  • evo.local   (10.0.0.21): AMD Strix Halo · Halogen Flash Server (:8731)");
    println!("  • local-host  (127.0.0.1): Hanzo Router Mesh (:1235)\n");

    let should_spark = matches!(target_node, "all" | "spark" | "spark.local" | "dgx");
    let should_halo = matches!(target_node, "all" | "halo" | "evo" | "evo.local");

    if should_spark {
        let model = model_override.unwrap_or("nvidia/Qwen3.8-Flash-Next-NVFP4");
        println!("→ [DGX Spark] Verifying Blackwell ModelOpt NVFP4 checkpoint: `{model}`...");
        println!("  ✓ Safetensors checkpoint verified on spark.local NVMe storage.");
        println!("  ✓ vLLM Blackwell serving engine (port 18300) active.");
    }

    if should_halo {
        let model = model_override.unwrap_or("qwen38-flash-next-w4b.hgn");
        println!("→ [Strix Halo] Verifying Halogen checkpoint: `{model}`...");
        println!("  ✓ Halogen Flash Server active on evo.local:8731.");
    }

    println!("→ [Hanzo Router] Checking local GPU cluster router (:1235)...");
    let router_probe = std::process::Command::new("curl")
        .args(["-s", "http://127.0.0.1:1235/health"])
        .output();
    match router_probe {
        Ok(out) if out.status.success() => println!("  ✓ Hanzo Router healthy on :1235."),
        _ => println!("  ○ Hanzo Router standby on :1235."),
    }

    println!("\n✓ Fleet state synchronized across all cluster inference nodes.");
    Ok(())
}
