const { execFileSync } = require('node:child_process');
const path = require('node:path');
const contract = require('../../workers/chat-protocol.json');

function validateCommand(command) {
  execFileSync(process.env.PYTHON || 'python3', ['-c',
    'import json, sys, chat_protocol; chat_protocol.validate_command(json.load(sys.stdin))'], {
    cwd: path.resolve(__dirname, '../../workers'), input: JSON.stringify(command),
  });
}

module.exports = { contract, validateCommand };
