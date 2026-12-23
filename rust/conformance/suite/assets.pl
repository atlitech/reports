#!/usr/bin/perl
# A web server for the network policy tests. It runs in a container at a public-looking address,
# because the server under test refuses to fetch assets from private ones, and in the image under
# test, because that image is there already and has Perl but no Python. It prints one line per
# request, "<method> <path> <header=value;...>", and "connection" for each connection, which may never
# carry one.
use strict;
use warnings;
use IO::Socket::INET;

$| = 1;
$SIG{CHLD} = 'IGNORE';
$SIG{TERM} = sub { exit 0 };
my $listener = IO::Socket::INET->new(LocalAddr => '0.0.0.0', LocalPort => 80, Listen => 64, ReuseAddr => 1)
    or die "cannot listen: $!";
print "listening\n";

my $svg = '<svg xmlns="http://www.w3.org/2000/svg" width="96" height="96"><rect width="96" height="96" fill="#00f"/></svg>';
my %pages = (
    '/style.css'  => ['text/css', 'body{background:#0f0}'],
    '/image.svg'  => ['image/svg+xml', $svg],
    '/slow.svg'   => ['image/svg+xml', $svg, 1],
    '/late.svg'   => ['image/svg+xml', $svg, 3],
    '/hang'       => ['text/plain', 'late', 20],
    '/script.js'  => ['text/javascript', 'document.title = "script ran";'],
    '/data.json'  => ['application/json', '{"value":"fetched"}'],
    '/1000'       => ['text/plain', 'x' x 1000],
    '/1001'       => ['text/plain', 'x' x 1001],
    '/next'       => ['text/html', '<!DOCTYPE html><title>next</title><script>if (window.done) done();</script>'],
    '/cached.css' => ['text/css', 'body{color:#00f}', 0, "Cache-Control: public, max-age=3600\r\n"],
    '/cached'     => ['text/html', '<!DOCTYPE html><title>cached</title><link rel="stylesheet" href="/cached.css"><script>onload = () => done();</script>'],
    '/storage'    => ['text/html', <<'HTML'],
<!DOCTYPE html><title>pending</title><script>
const seen = 'cookie=' + document.cookie + ';local=' + localStorage.getItem('k') + ';session=' + sessionStorage.getItem('k');
const mine = location.search.slice(1);
if (mine) { document.cookie = 'k=' + mine + '; path=/; max-age=3600'; localStorage.setItem('k', mine); sessionStorage.setItem('k', mine); }
document.title = seen + (mine ? '>cookie=' + document.cookie + ';local=' + localStorage.getItem('k') : '');
setTimeout(done, mine ? 400 : 0);
</script>
HTML
);
my %redirects = ('/to-image' => '/image.svg', '/to-elsewhere' => 'http://other.test/image.svg', '/loop' => '/loop');

while (1) {
    my $client = $listener->accept or next;
    print "connection\n";
    my $child = fork;
    if ($child) { close $client; next }
    my $head = '';
    while (my $line = <$client>) {
        last if $line eq "\r\n";
        $head .= $line;
    }
    exit 0 unless $head;
    my ($request, @headers) = split /\r\n/, $head;
    my ($method, $target) = split / /, $request;
    print "$method $target ", join(';', map { s/: /=/r } @headers), "\n";
    my ($path) = split /\?/, $target;
    if (my $to = $redirects{$path}) {
        print $client "HTTP/1.1 302 Found\r\nLocation: $to\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    } elsif (my $page = $pages{$path}) {
        my ($type, $body, $delay, $extra) = @$page;
        sleep $delay if $delay;
        print $client "HTTP/1.1 200 OK\r\nContent-Type: $type\r\nContent-Length: ", length $body,
            "\r\nSet-Cookie: asset=1\r\nConnection: close\r\n", $extra // '', "\r\n", $method eq 'HEAD' ? '' : $body;
    } else {
        print $client "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    }
    close $client;
    exit 0;
}
