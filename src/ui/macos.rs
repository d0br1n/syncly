//! What only a Mac knows.

use objc2_foundation::{NSString, NSUserDefaults};

/// With "natural scrolling" a Mac reports a wheel that is turned up as going down, for mice as well. That is how it
/// comes, and then the setting is not even stored.
pub fn wheel_is_turned_round() -> bool {
    let (settings, key) =
        (NSUserDefaults::standardUserDefaults(), NSString::from_str("com.apple.swipescrolldirection"));
    settings.objectForKey(&key).is_none() || settings.boolForKey(&key)
}
