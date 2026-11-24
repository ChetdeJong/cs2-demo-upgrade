import { resolve } from 'node:path';

import { $ } from 'bun';

import { requireEnv } from './shared';

const EXTRACT_REF_BIN = resolve('./target/release/extract-ref.exe');
const OUT_14089 = resolve('./data/14089_reference.json');

function parseDemoList(raw: string, envName: string): string[] {
	const paths = raw
		.split(',')
		.map((entry) => entry.trim())
		.filter((entry) => entry.length > 0);
	if (paths.length === 0) {
		throw new Error(`Environment variable ${envName} contains no demo paths`);
	}
	return paths;
}

async function ensureCompiled(binPath: string): Promise<void> {
	if (await Bun.file(binPath).exists()) {
		return;
	}
	console.log('extract-ref binary not found, building release binary...');
	await $`cargo build --release -p extract-ref`;
	if (!(await Bun.file(binPath).exists())) {
		throw new Error(`extract-ref binary still missing after build: ${binPath}`);
	}
}

async function main(): Promise<void> {
	const demos = parseDemoList(requireEnv('REF_DEMOS_14089'), 'REF_DEMOS_14089');
	for (const demoPath of demos) {
		if (!(await Bun.file(demoPath).exists())) {
			throw new Error(`Demo file not found: ${demoPath}`);
		}
	}

	await ensureCompiled(EXTRACT_REF_BIN);
	await $`${EXTRACT_REF_BIN} 14089 ${demos} -o ${OUT_14089}`;
}

await main();
