ARG JOBS=1
ARG BUILD_TYPE=release

FROM node:lts AS web
WORKDIR /web
COPY web .
RUN npm install -g yarn@1.22.22
RUN yarn config set network-timeout 300000
RUN yarn
RUN yarn build

FROM rust:1.94.1-bookworm AS neon
ARG JOBS
ARG BUILD_TYPE
RUN apt-get update && apt-get install -y git build-essential libtool libreadline-dev zlib1g-dev flex bison libseccomp-dev \
                      libssl-dev clang pkg-config libpq-dev cmake postgresql-client protobuf-compiler \
                      libprotobuf-dev libcurl4-openssl-dev openssl lsof libicu-dev \
                      libxml2-dev uuid-dev
RUN export PROTOC_VERSION=22.2 && curl -fsSL "https://github.com/protocolbuffers/protobuf/releases/download/v${PROTOC_VERSION}/protoc-${PROTOC_VERSION}-linux-$(uname -m | sed 's/aarch64/aarch_64/g').zip" -o "protoc.zip" \
        && unzip -q protoc.zip -d protoc \
        && mv protoc/bin/protoc /usr/local/bin/protoc \
        && mv protoc/include/google /usr/local/include/google \
        && rm -rf protoc.zip protoc
WORKDIR /neond
COPY neon /neond/neon
COPY patches /neond/patches
RUN ./patches/apply-neon-patches.sh neon
COPY postgres /neond/postgres
COPY rust-toolchain.toml .
RUN rustup target add aarch64-unknown-linux-gnu
RUN rustup target add x86_64-unknown-linux-gnu
RUN CARGO_BUILD_JOBS=$JOBS BUILD_TYPE=$BUILD_TYPE make -C neon -j $JOBS -s

FROM neon AS postgres
ARG JOBS
RUN apt-get update && apt-get install -y --no-install-recommends \
    libgeos-dev libproj-dev libjson-c-dev libprotobuf-c-dev protobuf-c-compiler \
    && rm -rf /var/lib/apt/lists/*
COPY Makefile .
COPY pgvector /neond/pgvector
RUN make vanillapg JOBS=$JOBS
RUN make neon-contrib JOBS=$JOBS
RUN make neon-contrib-extras JOBS=$JOBS
RUN make vector JOBS=$JOBS
RUN make postgis JOBS=$JOBS

FROM postgres AS deps
ARG JOBS
ARG BUILD_TYPE
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo "fn main() {}" > src/main.rs
RUN if [ "$BUILD_TYPE" = "release" ]; then \
        CARGO_BUILD_JOBS=$JOBS BUILD_TYPE=$BUILD_TYPE cargo build --jobs $JOBS --release; \
    else \
        CARGO_BUILD_JOBS=$JOBS BUILD_TYPE=$BUILD_TYPE cargo build --jobs $JOBS; \
    fi

FROM deps AS server
ARG JOBS
ARG BUILD_TYPE
RUN rm -rf src target/${BUILD_TYPE}/deps/neond-* target/${BUILD_TYPE}/neond*
COPY --from=web /web/dist /neond/web/dist
# Note: this restores the unpatched neon sources (patches/neon/*.patch only touch the pageserver,
# safekeeper and neon Postgres extension, which are already built in the neon stage; neond itself
# only depends on neon client crates).
COPY . .
RUN if [ "$BUILD_TYPE" = "release" ]; then \
        CARGO_BUILD_JOBS=$JOBS BUILD_TYPE=$BUILD_TYPE cargo build --jobs $JOBS --release; \
    else \
        CARGO_BUILD_JOBS=$JOBS BUILD_TYPE=$BUILD_TYPE cargo build --jobs $JOBS; \
    fi

FROM debian:bookworm-slim
ARG BUILD_TYPE
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl pgbouncer libssl3 libpq5 libreadline8 libseccomp2 libcurl4 libicu72 zlib1g liblz4-1 libzstd1 libxml2 libkrb5-3 libuuid1 \
    libgeos-c1v5 libproj25 proj-data libjson-c5 libprotobuf-c1 \
    && rm -rf /var/lib/apt/lists/*
RUN groupadd --system --gid 600 neond && useradd --system --uid 600 --gid 600 --create-home --home-dir /home/neond --shell /bin/bash neond
COPY --from=server /neond/target/${BUILD_TYPE}/neond /usr/local/bin/neond
COPY --from=server /neond/neon/target/${BUILD_TYPE}/safekeeper /usr/local/share/neon/bin/safekeeper
COPY --from=server /neond/neon/target/${BUILD_TYPE}/pageserver /usr/local/share/neon/bin/pageserver
COPY --from=server /neond/neon/target/${BUILD_TYPE}/compute_ctl /usr/local/share/neon/bin/compute_ctl
COPY --from=server /neond/neon/target/${BUILD_TYPE}/storage_broker /usr/local/share/neon/bin/storage_broker
COPY --from=server /neond/neon/target/${BUILD_TYPE}/storage_controller /usr/local/share/neon/bin/storage_controller
COPY --from=server /neond/neon/pg_install /usr/local/share/neon/pg_install
ENV NEON_BINARIES_DIR=/usr/local/share/neon/bin
ENV PG_INSTALL_DIR=/usr/local/share/neon/pg_install
RUN mkdir -p /neond && chown -R neond:neond /neond /usr/local/share/neon
WORKDIR /neond
USER neond
ENTRYPOINT ["/usr/local/bin/neond"]
