<?php

function fail( $message ) {
    error_log( $message );
    header( 'HTTP/500 Error!' );
    print $message;
    exit( 0 );
}

// Load the local config.php from the directory the requested script is served
// from. That file sets $BUGMASH_DIR to the directory containing the real
// config.php with the database credentials. SCRIPT_FILENAME is used rather
// than __DIR__ because __DIR__ resolves symlinks, so it would point at the
// directory holding the target of a symlinked script instead of the directory
// the script is served from. See www/config.php.sample.
require_once dirname( $_SERVER['SCRIPT_FILENAME'] ) . '/config.php';
require_once $BUGMASH_DIR . '/config.php';
$_GH_BASE_URL = "https://github.com/";
$_PHAB_BASE_URL = "https://phabricator.services.mozilla.com";

function updateTags( $newTags ) {
    global $_DB;

    $stmt = $_DB->prepare( 'DELETE FROM tags WHERE bug=?' );
    if ($_DB->errno) fail( 'Error preparing tag deletion: ' . $_DB->error );
    foreach ($newTags AS $bug => $tagList) {
        $stmt->bind_param( 's', $bug );
        $stmt->execute();
        if ($stmt->errno) fail( 'Error inserting to metadata: ' . $stmt->error );
    }
    $stmt->close();

    $stmt = $_DB->prepare( 'INSERT INTO tags (bug, tag) VALUES (?, ?)' );
    if ($_DB->errno) fail( 'Error preparing tag insertion: ' . $_DB->error );
    foreach ($newTags AS $bug => $tagList) {
        foreach (explode( ',', $tagList ) AS $tag) {
            $tag = trim( $tag );
            if (strlen( $tag ) > 0) {
                $stmt->bind_param( 'ss', $bug, $tag );
                $stmt->execute();
                if ($stmt->errno) fail( 'Error inserting to metadata: ' . $stmt->error );
            }
        }
    }
    $stmt->close();
}

function escapeHTML( $stuff ) {
    $stuff = str_replace( '&', '&amp;', $stuff );
    $stuff = str_replace( array( '<', '>', '"' ), array( '&lt;', '&gt;', '&quot;' ), $stuff );
    return $stuff;
}

function isGithubIssue( $bugid ) {
    return (strpos( $bugid, '#' ) !== FALSE);
}

function isGithubCommit( $bugid ) {
    return (strlen( $bugid ) - strpos( $bugid, '#' )) >= 40;
}

function isPhabDiff( $bugid ) {
    return (strval($bugid)[0] == 'D');
}

function makeBugLink( $bugid ) {
    global $_BASE_URL, $_GH_BASE_URL, $_PHAB_BASE_URL;

    if (isGithubIssue( $bugid )) {
	$type = isGithubCommit( $bugid ) ? '/commit/' : '/issues/';
	return sprintf( '<a href="%s">%s</a>',
                        $_GH_BASE_URL . str_replace( '#', $type, $bugid ),
		        $bugid );
    } else if (isPhabDiff( $bugid )) {
        return sprintf( '<a href="%s/%s">%s</a>',
		        $_PHAB_BASE_URL, $bugid, $bugid );
    } else {
        return sprintf( '<a href="%s">%s</a>',
                        $_BASE_URL . '/show_bug.cgi?id=' . $bugid,
		        "Bug " . $bugid );
    }
}

?>
