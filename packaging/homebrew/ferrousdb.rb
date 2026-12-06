# Homebrew formula for the `ferrousdb` shell, from the archives of a GitHub release.
#
# It is meant for the tap cleissonbarbosa/tap (`brew install cleissonbarbosa/tap/ferrousdb`),
# whose repository, cleissonbarbosa/homebrew-tap, does not exist yet. After each release,
# set `version` and the four `sha256` from the release's SHA256SUMS.

class Ferrousdb < Formula
  desc "Embedded SQL database for coding agents, with preview, undo and branches"
  homepage "https://github.com/cleissonbarbosa/FerrousDB"
  version "0.1.0-rc.4"
  license "AGPL-3.0-or-later"

  on_macos do
    on_arm do
      url "https://github.com/cleissonbarbosa/FerrousDB/releases/download/v#{version}/ferrousdb-#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "f3a41762c335830b939214d797a7bf98488b4c5accdde49746a6864f5705a247"
    end
    on_intel do
      url "https://github.com/cleissonbarbosa/FerrousDB/releases/download/v#{version}/ferrousdb-#{version}-x86_64-apple-darwin.tar.gz"
      sha256 "95c96b97646f440e0d0ae7fd26ce14f044f503c094f2147e4893efa80b9ca1da"
    end
  end

  # Linked to musl, so it runs on any Linux.
  on_linux do
    on_arm do
      url "https://github.com/cleissonbarbosa/FerrousDB/releases/download/v#{version}/ferrousdb-#{version}-aarch64-unknown-linux-musl.tar.gz"
      sha256 "7f36e2fac49d5bf2b886e8bb1235edf4d2a4bf725696a4372da48c8e0b3faae1"
    end
    on_intel do
      url "https://github.com/cleissonbarbosa/FerrousDB/releases/download/v#{version}/ferrousdb-#{version}-x86_64-unknown-linux-musl.tar.gz"
      sha256 "db122a980e54ed340e847d27c223a31bbbef5a2de408b05a551d6295491fa833"
    end
  end

  def install
    bin.install "ferrousdb"
  end

  test do
    assert_equal "ferrousdb #{version}", shell_output("#{bin}/ferrousdb --version").strip
    output = shell_output("#{bin}/ferrousdb --json -c \"SELECT 1 AS ok\" #{testpath}/test.ferrous")
    assert_match '"rows":[[1]]', output
  end
end
