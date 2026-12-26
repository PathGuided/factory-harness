# Changelog

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Added
- `factory-harness run` gives a spec to an OpenRouter model in a clean Git checkout, with Modulator's build rules and finish checks.
- Events on stdout, and commands on stdin to steer, queue work, interrupt and answer.
- Decision requests that wait for an answer, then save the run and exit.
- `factory-harness resume` continues a saved or killed run in the same checkout or in a fresh clone.
- `--shell-user` runs the agent's commands as a user who cannot read the API key or the event log.
