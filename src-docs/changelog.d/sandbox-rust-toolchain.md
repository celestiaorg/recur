### Fixed

- Agents in a sandbox can install their own toolchains and packages: the default network rule allows the installers and package registries of common languages (Node, Bun, Deno, Python, conda, Rust, Go, Ruby, Java and Kotlin, PHP, .NET, Elixir, Dart, Swift, Haskell, Zig, R and mise), and sandboxes come with a C compiler and linker, which Rust, native Node modules and Python wheels need.
