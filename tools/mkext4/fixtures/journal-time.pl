# Replace debugfs's clock in one known checksum-v3 commit block.
use strict;
use warnings;

my ($path, $size, $header, $commit, $seconds) = @ARGV;
open my $image, '+<:raw', $path or die "$path: $!\n";

sub read_block {
    my ($number) = @_;
    seek $image, $number * $size, 0 or die "$path: $!\n";
    read($image, my $block, $size) == $size or die "short journal block\n";
    return $block;
}

sub crc32c {
    my ($crc, $bytes) = @_;
    for my $byte (unpack 'C*', $bytes) {
        $crc ^= $byte;
        for (1 .. 8) {
            my $low = $crc & 1;
            $crc = ($crc >> 1) ^ ($low ? 0x82f63b78 : 0);
        }
    }
    return $crc;
}

my $head = read_block($header);
my $block = read_block($commit);
die "wrong journal header or commit\n"
    unless substr($head, 0, 8) eq pack('NN', 0xC03B3998, 4)
        && substr($block, 0, 8) eq pack('NN', 0xC03B3998, 2)
        && (unpack('N', substr($head, 0x28, 4)) & 0x10);

my $seed = crc32c(0xffffffff, substr($head, 0x30, 16));
my $original = unpack('N', substr($block, 0x10, 4, "\0" x 4));
die "wrong original commit checksum\n" unless crc32c($seed, $block) == $original;
substr($block, 0x30, 12, pack('Q>N', $seconds, 0));
substr($block, 0x10, 4, pack('N', crc32c($seed, $block)));
seek $image, $commit * $size, 0 or die "$path: $!\n";
print {$image} $block or die "$path: $!\n";
close $image or die "$path: $!\n";
