FROM oven/bun:1.5.0@sha256:01967713f1169462f5d7a800801b3371a1061262bb44b9425a9049cee5d8eed8 AS web
WORKDIR /app
COPY . /app
RUN --mount=type=cache,id=bun,target=/root/.bun/install/cache bun install --frozen-lockfile
RUN bun run build

FROM rust:1-bookworm AS server
WORKDIR /usr/src/app
COPY . .
RUN cargo build --release

FROM gcr.io/distroless/cc-debian12
WORKDIR /app
COPY --from=web /app/dist /app/dist
COPY --from=server /usr/src/app/target/release/release-date-sorterer /app/release-date-sorterer
ENTRYPOINT ["/app/release-date-sorterer"]
