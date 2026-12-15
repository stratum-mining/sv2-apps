FROM rustlang/rust:nightly-bookworm

# Use the dated nightly already installed in the image, including when the
# repository's rust-toolchain.toml selects a different toolchain.
ENV RUSTUP_TOOLCHAIN=${RUST_VERSION}

RUN apt-get update \
    && apt-get install --yes --no-install-recommends \
        capnproto \
        clang \
        cmake \
        libcapnp-dev \
        libssl-dev \
        pkg-config \
    && rm -rf /var/lib/apt/lists/*

RUN cargo install cargo-docs-rs --locked

RUN useradd --create-home --uid 1000 docs \
    && mkdir --parents /workspace \
    && chown --recursive docs:docs /usr/local/cargo /workspace

WORKDIR /workspace
COPY --chown=docs:docs . .

USER docs

# Cache dependencies for the whole workspace before Docker disables networking.
RUN cargo fetch --locked

ENTRYPOINT ["./scripts/docs-rs-check.sh"]
