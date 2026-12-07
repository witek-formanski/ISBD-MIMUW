IMAGE ?= isbd-mimuw-db:latest

.PHONY: all test docker run e2e pit

all:
	cargo build --release --locked

test:
	cargo test --locked

# context is projects/ because of proj2
docker:
	docker build -f Dockerfile -t $(IMAGE) ..

run: all
	./target/release/proj3

# needs Docker and curl
e2e: docker
	./tests/e2e.sh $(IMAGE)

# needs Go and Docker
pit: docker
	cd ../../pit && go test ./tests -count=1 -v -interface-version=1 \
		-db-run-docker=true -db-image=$(IMAGE) -db-memory=104857600
