# Homebrew formula template for FerrousDB (`ferrousdb` CLI + MCP + pgwire server).
# Tap usage: brew install cleissonbarbosa/tap/ferrousdb

class Ferrousdb < Formula
  desc "AI-first embedded SQL database in Rust with strict typing, preview, undo, branching, MCP & pgwire"
  homepage "https://github.com/cleissonbarbosa/FerrousDB"
  version "0.1.0-rc.3"
  license "MIT"

  on_macos do
    if Hardware::CPU.arm?
      url "https://github.com/cleissonbarbosa/FerrousDB/releases/download/v#{version}/ferrousdb-v#{version}-aarch64-apple-darwin.tar.gz"
      # sha256 "<updated-by-release-workflow>"
    else
      url "https://github.com/cleissonbarbosa/FerrousDB/releases/download/v#{version}/ferrousdb-v#{version}-x86_64-apple-darwin.tar.gz"
      # sha256 "<updated-by-release-workflow>"
    end
  end

  on_linux do
    if Hardware::CPU.arm?
      url "https://github.com/cleissonbarbosa/FerrousDB/releases/download/v#{version}/ferrousdb-v#{version}-aarch64-unknown-linux-gnu.tar.gz"
      # sha256 "<updated-by-release-workflow>"
    else
      url "https://github.com/cleissonbarbosa/FerrousDB/releases/download/v#{version}/ferrousdb-v#{version}-x86_64-unknown-linux-gnu.tar.gz"
      # sha256 "<updated-by-release-workflow>"
    end
  end

  def install
    bin.install "ferrousdb"
  end

  test do
    output = shell_output("#{bin}/ferrousdb --json -c \"SELECT 1 AS ok\" #{testpath}/test.ferrous")
    assert_match '"rows":[[1]]', output
  end
end
