CARGO = ./scripts/cargo
KVM_WORKERS ?= 1
.PHONY: build run release check browsers test verify deps audit outdated smoke guest test-vm test-pi test-packages test-artifacts test-deployments

build:
	$(CARGO) build --locked

run: build
	./target/debug/lumi serve

release:
	$(CARGO) build --release --locked

check: build
	$(CARGO) fmt --check
	$(CARGO) clippy --locked --all-targets --all-features -- -D warnings
	npm --prefix web run format:check
	npm --prefix web run check

browsers: build
	cd web && ./node_modules/.bin/playwright install --only-shell chromium

test-pi:
	npm --prefix guest ci --ignore-scripts --no-audit --no-fund
	node --test guest/pi.test.mjs

test: build test-pi
	python3 -B -m unittest discover -s guest -p 'test_*.py'
	$(CARGO) test --locked --all-features
	npm --prefix web run test:e2e

verify: check test

deps:
	$(MAKE) --keep-going audit outdated

audit:
	$(CARGO) audit

outdated:
	# SmolVM and Lumi must resolve to the same native SQLite library.
	$(CARGO) outdated --root-deps-only --exclude rusqlite
	$(CARGO) info rusqlite

smoke: build
	umask 077 && ./target/debug/lumi vm-smoke

guest:
	tar -C guest -cf - Containerfile package.json package-lock.json check.mjs | docker build -t lumi-dev-tools:local -f Containerfile -
	docker run --rm --network none --cap-drop ALL --shm-size=192m lumi-dev-tools:local node /opt/lumi/check.mjs

test-artifacts: build
	umask 077 && cd web && LUMI_KVM_TEST=1 LUMI_APT_TEST=1 ./node_modules/.bin/playwright test --workers=1 --output=../target/artifacts-results tests/artifacts.spec.ts

test-packages: build
	umask 077 && cd web && LUMI_KVM_TEST=1 LUMI_APT_TEST=1 ./node_modules/.bin/playwright test --workers=1 --output=../target/packages-results tests/packages.spec.ts

test-deployments: build
	umask 077 && cd web && LUMI_KVM_TEST=1 ./node_modules/.bin/playwright test --workers=1 --output=../target/deployments-results tests/deployments.spec.ts

test-vm: build
	umask 077 && cd web && LUMI_KVM_TEST=1 ./node_modules/.bin/playwright test --workers=$(KVM_WORKERS) --output=../target/vm-results tests/persistent.spec.ts tests/direct.spec.ts tests/published.spec.ts tests/deployments.spec.ts tests/network.spec.ts tests/network-peers.spec.ts tests/ingress.spec.ts tests/lifecycle.spec.ts tests/capacity.spec.ts tests/services.spec.ts tests/operations-vm.spec.ts
