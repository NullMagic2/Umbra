//! Module: hex_toolkit.emoji_completion.emoji_data
//! Purpose: Hold the builtin English emoji table that emoji completion searches.
//! Created: 2026-11-12
//! Architecture: Generated data parsed by emoji_completion into its owned table. Source: GTK
//! 3.24.52 resource /org/gtk/libgtk/emoji/en.data (GTK team, from emojibase data, MIT), one row
//! per emoji in GTK order: hex code points (0 marks the skin-tone slot), a tab, the name, a
//! tab, then the keywords separated by vertical bars. Written by the r03 emoji generator.

pub(super) const BUILTIN_EMOJI_ROWS: &str = r#"1f600	grinning face	cheerful|cheery|face|grin|grinning|happy|laugh|nice|smile|smiling|teeth
1f603	grinning face with big eyes	awesome|big|eyes|face|grin|grinning|happy|mouth|open|smile|smiling|teeth|yay
1f604	grinning face with smiling eyes	eye|eyes|face|grin|grinning|happy|laugh|lol|mouth|open|smile|smiling
1f601	beaming face with smiling eyes	beaming|eye|eyes|face|grin|grinning|happy|nice|smile|smiling|teeth
1f606	grinning squinting face	closed|eyes|face|grinning|haha|hahaha|happy|laugh|lol|mouth|open|rofl|smile|smiling|squinting
1f605	grinning face with sweat	cold|dejected|excited|face|grinning|mouth|nervous|open|smile|smiling|stress|stressed|sweat
1f923	rolling on the floor laughing	crying|face|floor|funny|haha|happy|hehe|hilarious|joy|laugh|lmao|lol|rofl|roflmao|rolling|tear
1f602	face with tears of joy	crying|face|feels|funny|haha|happy|hehe|hilarious|joy|laugh|lmao|lol|rofl|roflmao|tear
1f642	slightly smiling face	face|happy|slightly|smile|smiling
1f643	upside-down face	face|hehe|smile|upside-down
1fae0	melting face	disappear|dissolve|embarrassed|face|haha|heat|hot|liquid|lol|melt|melting|sarcasm|sarcastic
1f609	winking face	face|flirt|heartbreaker|sexy|slide|tease|wink|winking|winks
1f60a	smiling face with smiling eyes	blush|eye|eyes|face|glad|satisfied|smile|smiling
1f607	smiling face with halo	angel|angelic|angels|blessed|face|fairy|fairytale|fantasy|halo|happy|innocent|peaceful|smile|smiling|spirit|tale
1f970	smiling face with hearts	3|adore|crush|face|heart|hearts|ily|love|romance|smile|smiling|you
1f60d	smiling face with heart-eyes	143|bae|eye|face|feels|heart-eyes|hearts|ily|kisses|love|romance|romantic|smile|xoxo
1f929	star-struck	excited|eyes|face|grinning|smile|star|starry-eyed|wow
1f618	face blowing a kiss	adorbs|bae|blowing|face|flirt|heart|ily|kiss|love|lover|miss|muah|romantic|smooch|xoxo|you
1f617	kissing face	143|date|dating|face|flirt|ily|kiss|love|smooch|smooches|xoxo|you
263a	smiling face	face|happy|outlined|relaxed|smile|smiling
1f61a	kissing face with closed eyes	143|bae|blush|closed|date|dating|eye|eyes|face|flirt|ily|kisses|kissing|smooches|xoxo
1f619	kissing face with smiling eyes	143|closed|date|dating|eye|eyes|face|flirt|ily|kiss|kisses|kissing|love|night|smile|smiling
1f972	smiling face with tear	face|glad|grateful|happy|joy|pain|proud|relieved|smile|smiley|smiling|tear|touched
1f60b	face savoring food	delicious|eat|face|food|full|hungry|savor|smile|smiling|tasty|um|yum|yummy
1f61b	face with tongue	awesome|cool|face|nice|party|stuck-out|sweet|tongue
1f61c	winking face with tongue	crazy|epic|eye|face|funny|joke|loopy|nutty|party|stuck-out|tongue|wacky|weirdo|wink|winking|yolo
1f92a	zany face	crazy|eye|eyes|face|goofy|large|small|zany
1f61d	squinting face with tongue	closed|eye|eyes|face|gross|horrible|omg|squinting|stuck-out|taste|tongue|whatever|yolo
1f911	money-mouth face	face|money|money-mouth|mouth|paid
1f917	smiling face with open hands	face|hands|hug|hugging|open|smiling
1f92d	face with hand over mouth	face|giggle|giggling|hand|mouth|oops|realization|secret|shock|sudden|surprise|whoops
1fae2	face with open eyes and hand over mouth	amazement|awe|disbelief|embarrass|eyes|face|gasp|hand|mouth|omg|open|over|quiet|scared|shock|surprise
1fae3	face with peeking eye	captivated|embarrass|eye|face|hide|hiding|peek|peeking|peep|scared|shy|stare
1f92b	shushing face	face|quiet|shh|shush|shushing
1f914	thinking face	chin|consider|face|hmm|ponder|pondering|thinking|wondering
1fae1	saluting face	face|good|luck|ma’am|ok|respect|salute|saluting|sir|troops|yes
1f910	zipper-mouth face	face|keep|mouth|quiet|secret|shut|zip|zipper|zipper-mouth
1f928	face with raised eyebrow	disapproval|disbelief|distrust|emoji|eyebrow|face|hmm|mild|raised|skeptic|skeptical|skepticism|surprise|what
1f610	neutral face	awkward|blank|deadpan|expressionless|face|fine|jealous|meh|neutral|oh|shade|straight|unamused|unhappy|unimpressed|whatever
1f611	expressionless face	awkward|dead|expressionless|face|fine|inexpressive|jealous|meh|not|oh|omg|straight|uh|unhappy|unimpressed|whatever
1f636	face without mouth	awkward|blank|expressionless|face|mouth|mouthless|mute|quiet|secret|silence|silent|speechless
1fae5	dotted line face	depressed|disappear|dotted|face|hidden|hide|introvert|invisible|line|meh|whatever|wtv
1f636 200d 1f32b fe0f	face in clouds	absentminded|clouds|face|fog|head
1f60f	smirking face	boss|dapper|face|flirt|homie|kidding|leer|shade|slick|sly|smirk|smug|snicker|suave|suspicious|swag
1f612	unamused face	...|bored|face|fine|jealous|jel|jelly|pissed|smh|ugh|uhh|unamused|unhappy|weird|whatever
1f644	face with rolling eyes	eyeroll|eyes|face|rolling|shade|ugh|whatever
1f62c	grimacing face	awk|awkward|dentist|face|grimace|grimacing|grinning|smile|smiling
1f62e 200d 1f4a8	face exhaling	blow|blowing|exhale|exhaling|exhausted|face|gasp|groan|relief|sigh|smiley|smoke|whisper|whistle
1f925	lying face	face|liar|lie|lying|pinocchio
1fae8	shaking face	crazy|daze|earthquake|face|omg|panic|shaking|shock|surprise|vibrate|whoa|wow
1f642 200d 2194 fe0f	head shaking horizontally	head|horizontally|no|shake|shaking
1f642 200d 2195 fe0f	head shaking vertically	head|nod|shaking|vertically|yes
1f60c	relieved face	calm|face|peace|relief|relieved|zen
1f614	pensive face	awful|bored|dejected|died|disappointed|face|losing|lost|pensive|sad|sucks
1f62a	sleepy face	crying|face|good|night|sad|sleep|sleeping|sleepy|tired
1f924	drooling face	drooling|face
1f634	sleeping face	bed|bedtime|face|good|goodnight|nap|night|sleep|sleeping|tired|whatever|yawn|zzz
1fae9	face with bags under eyes	bags|bored|exhausted|eyes|face|fatigued|late|sleepy|tired|weary
1f637	face with medical mask	cold|dentist|dermatologist|doctor|dr|face|germs|mask|medical|medicine|sick
1f912	face with thermometer	face|ill|sick|thermometer
1f915	face with head-bandage	bandage|face|head-bandage|hurt|injury|ouch
1f922	nauseated face	face|gross|nasty|nauseated|sick|vomit
1f92e	face vomiting	barf|ew|face|gross|puke|sick|spew|throw|up|vomit|vomiting
1f927	sneezing face	face|fever|flu|gesundheit|sick|sneeze|sneezing
1f975	hot face	dying|face|feverish|heat|hot|panting|red-faced|stroke|sweating|tongue
1f976	cold face	blue|blue-faced|cold|face|freezing|frostbite|icicles|subzero|teeth
1f974	woozy face	dizzy|drunk|eyes|face|intoxicated|mouth|tipsy|uneven|wavy|woozy
1f635	face with crossed-out eyes	crossed-out|dead|dizzy|eyes|face|feels|knocked|out|sick|tired
1f635 200d 1f4ab	face with spiral eyes	confused|dizzy|eyes|face|hypnotized|omg|smiley|spiral|trouble|whoa|woah|woozy
1f92f	exploding head	blown|explode|exploding|head|mind|mindblown|no|shocked|way
1f920	cowboy hat face	cowboy|cowgirl|face|hat
1f973	partying face	bday|birthday|celebrate|celebration|excited|face|happy|hat|hooray|horn|party|partying
1f978	disguised face	disguise|eyebrow|face|glasses|incognito|moustache|mustache|nose|person|spy|tache|tash
1f60e	smiling face with sunglasses	awesome|beach|bright|bro|chilling|cool|face|rad|relaxed|shades|slay|smile|style|sunglasses|swag|win
1f913	nerd face	brainy|clever|expert|face|geek|gifted|glasses|intelligent|nerd|smart
1f9d0	face with monocle	classy|face|fancy|monocle|rich|stuffy|wealthy
1f615	confused face	befuddled|confused|confusing|dunno|face|frown|hm|meh|not|sad|sorry|sure
1fae4	face with diagonal mouth	confused|confusion|diagonal|disappointed|doubt|doubtful|face|frustrated|frustration|meh|mouth|skeptical|unsure|whatever|wtv
1f61f	worried face	anxious|butterflies|face|nerves|nervous|sad|stress|stressed|surprised|worried|worry
1f641	slightly frowning face	face|frown|frowning|sad|slightly
2639	frowning face	face|frown|frowning|sad
1f62e	face with open mouth	believe|face|forgot|mouth|omg|open|shocked|surprised|sympathy|unbelievable|unreal|whoa|wow|you
1f62f	hushed face	epic|face|hushed|omg|stunned|surprised|whoa|woah
1f632	astonished face	astonished|cost|face|no|omg|shocked|totally|way
1f633	flushed face	amazed|awkward|crazy|dazed|dead|disbelief|embarrassed|face|flushed|geez|heat|hot|impressed|jeez|what|wow
1faea	distorted face	anxiety|bloated|panic|shocked|surprised|vulnerable
1f97a	pleading face	begging|big|eyes|face|mercy|not|pleading|please|pretty|puppy|sad|why
1f979	face holding back tears	admiration|aww|back|cry|embarrassed|face|feelings|grateful|gratitude|holding|joy|please|proud|resist|sad|tears
1f626	frowning face with open mouth	caught|face|frown|frowning|guard|mouth|open|scared|scary|surprise|what|wow
1f627	anguished face	anguished|face|forgot|scared|scary|stressed|surprise|unhappy|what|wow
1f628	fearful face	afraid|anxious|blame|face|fear|fearful|scared|worried
1f630	anxious face with sweat	anxious|blue|cold|eek|face|mouth|nervous|open|rushed|scared|sweat|yikes
1f625	sad but relieved face	anxious|call|close|complicated|disappointed|face|not|relieved|sad|sweat|time|whew
1f622	crying face	awful|cry|crying|face|feels|miss|sad|tear|triste|unhappy
1f62d	loudly crying face	bawling|cry|crying|face|loudly|sad|sob|tear|tears|unhappy
1f631	face screaming in fear	epic|face|fear|fearful|munch|scared|scream|screamer|screaming|shocked|surprised|woah
1f616	confounded face	annoyed|confounded|confused|cringe|distraught|face|feels|frustrated|mad|sad
1f623	persevering face	concentrate|concentration|face|focus|headache|persevere|persevering
1f61e	disappointed face	awful|blame|dejected|disappointed|face|fail|losing|sad|unhappy
1f613	downcast face with sweat	close|cold|downcast|face|feels|headache|nervous|sad|scared|sweat|yikes
1f629	weary face	crying|face|fail|feels|hungry|mad|nooo|sad|sleepy|tired|unhappy|weary
1f62b	tired face	cost|face|feels|nap|sad|sneeze|tired
1f971	yawning face	bedtime|bored|face|goodnight|nap|night|sleep|sleepy|tired|whatever|yawn|yawning|zzz
1f624	face with steam from nose	anger|angry|face|feels|fume|fuming|furious|fury|mad|nose|steam|triumph|unhappy|won
1f621	enraged face	anger|angry|enraged|face|feels|mad|maddening|pouting|rage|red|shade|unhappy|upset
1f620	angry face	anger|angry|blame|face|feels|frustrated|mad|maddening|rage|shade|unhappy|upset
1f92c	face with symbols on mouth	censor|cursing|cussing|face|mad|mouth|pissed|swearing|symbols
1f608	smiling face with horns	demon|devil|evil|face|fairy|fairytale|fantasy|horns|purple|shade|smile|smiling|tale
1f47f	angry face with horns	angry|demon|devil|evil|face|fairy|fairytale|fantasy|horns|imp|mischievous|purple|shade|tale
1f480	skull	body|dead|death|face|fairy|fairytale|i’m|lmao|monster|tale|yolo
2620	skull and crossbones	bone|crossbones|dead|death|face|monster|skull
1f4a9	pile of poo	bs|comic|doo|dung|face|fml|monster|pile|poo|poop|smelly|smh|stink|stinks|stinky|turd
1f921	clown face	clown|face
1f479	ogre	creature|devil|face|fairy|fairytale|fantasy|mask|monster|scary|tale
1f47a	goblin	angry|creature|face|fairy|fairytale|fantasy|mask|mean|monster|tale
1f47b	ghost	boo|creature|excited|face|fairy|fairytale|fantasy|halloween|haunting|monster|scary|silly|tale
1f47d	alien	creature|extraterrestrial|face|fairy|fairytale|fantasy|monster|space|tale|ufo
1f47e	alien monster	alien|creature|extraterrestrial|face|fairy|fairytale|fantasy|game|gamer|games|monster|pixelated|space|tale|ufo
1f916	robot	face|monster
1f63a	grinning cat	animal|cat|face|grinning|mouth|open|smile|smiling
1f638	grinning cat with smiling eyes	animal|cat|eye|eyes|face|grin|grinning|smile|smiling
1f639	cat with tears of joy	animal|cat|face|joy|laugh|laughing|lol|tear|tears
1f63b	smiling cat with heart-eyes	animal|cat|eye|face|heart|heart-eyes|love|smile|smiling
1f63c	cat with wry smile	animal|cat|face|ironic|smile|wry
1f63d	kissing cat	animal|cat|closed|eye|eyes|face|kiss|kissing
1f640	weary cat	animal|cat|face|oh|surprised|weary
1f63f	crying cat	animal|cat|cry|crying|face|sad|tear
1f63e	pouting cat	animal|cat|face|pouting
1f648	see-no-evil monkey	embarrassed|evil|face|forbidden|forgot|gesture|hide|monkey|no|omg|prohibited|scared|secret|smh|watch
1f649	hear-no-evil monkey	animal|ears|evil|face|forbidden|gesture|hear|listen|monkey|no|not|prohibited|secret|shh|tmi
1f64a	speak-no-evil monkey	animal|evil|face|forbidden|gesture|monkey|no|not|oops|prohibited|quiet|secret|speak|stealth
1f48c	love letter	heart|letter|love|mail|romance|valentine
1f498	heart with arrow	143|adorbs|arrow|cupid|date|emotion|heart|ily|love|romance|valentine
1f49d	heart with ribbon	143|anniversary|emotion|heart|ily|kisses|ribbon|valentine|xoxo
1f496	sparkling heart	143|emotion|excited|good|heart|ily|kisses|morning|night|sparkle|sparkling|xoxo
1f497	growing heart	143|emotion|excited|growing|heart|heartpulse|ily|kisses|muah|nervous|pulse|xoxo
1f493	beating heart	143|beating|cardio|emotion|heart|heartbeat|ily|love|pulsating|pulse
1f49e	revolving hearts	143|adorbs|anniversary|emotion|heart|hearts|revolving
1f495	two hearts	143|anniversary|date|dating|emotion|heart|hearts|ily|kisses|love|loving|two|xoxo
1f49f	heart decoration	143|decoration|emotion|heart|hearth|purple|white
2763	heart exclamation	exclamation|heart|heavy|mark|punctuation
1f494	broken heart	break|broken|crushed|emotion|heart|heartbroken|lonely|sad
2764 fe0f 200d 1f525	heart on fire	burn|fire|heart|love|lust|sacred
2764 fe0f 200d 1fa79	mending heart	healthier|heart|improving|mending|recovering|recuperating|well
2764	red heart	emotion|heart|love|red
1fa77	pink heart	143|adorable|cute|emotion|heart|ily|like|love|pink|special|sweet
1f9e1	orange heart	143|heart|orange
1f49b	yellow heart	143|cardiac|emotion|heart|ily|love|yellow
1f49a	green heart	143|emotion|green|heart|ily|love|romantic
1f499	blue heart	143|blue|emotion|heart|ily|love|romance
1fa75	light blue heart	143|blue|cute|cyan|emotion|heart|ily|light|like|love|sky|special|teal
1f49c	purple heart	143|bestest|emotion|heart|ily|love|purple
1f90e	brown heart	143|brown|heart
1f5a4	black heart	black|evil|heart|wicked
1fa76	grey heart	143|emotion|gray|grey|heart|ily|love|silver|slate|special
1f90d	white heart	143|heart|white
1f48b	kiss mark	dating|emotion|heart|kiss|kissing|lips|mark|romance|sexy
1f4af	hundred points	100|a+|agree|clearly|definitely|faithful|fleek|full|hundred|keep|perfect|point|score|true|truth|yup
1f4a2	anger symbol	anger|angry|comic|mad|symbol|upset
1faef	fight cloud	argument|brawl|debate|disagreement|fight|ruckus|wrestle
1f4a5	collision	bomb|boom|collide|comic|explode
1f4ab	dizzy	comic|shining|shooting|star|stars
1f4a6	sweat droplets	comic|drip|droplet|droplets|drops|splashing|squirt|sweat|water|wet|work|workout
1f4a8	dashing away	away|cloud|comic|dash|dashing|fart|fast|go|gone|gotta|running|smoke
1f573	hole	hole
1f4ac	speech balloon	balloon|bubble|comic|dialog|message|sms|speech|talk|text|typing
1f441 fe0f 200d 1f5e8 fe0f	eye in speech bubble	balloon|bubble|eye|speech|witness
1f5e8	left speech bubble	balloon|bubble|dialog|left|speech
1f5ef	right anger bubble	anger|angry|balloon|bubble|mad|right
1f4ad	thought balloon	balloon|bubble|cartoon|cloud|comic|daydream|decisions|dream|idea|invent|invention|realize|think|thoughts|wonder
1f4a4	ZZZ	comic|good|goodnight|night|sleep|sleeping|sleepy|tired|zzz
1f44b 0	waving hand	bye|cya|g2g|greetings|gtg|hand|hello|hey|hi|later|outtie|ttfn|ttyl|wave|yo|you
1f91a 0	raised back of hand	back|backhand|hand|raised
1f590 0	hand with fingers splayed	finger|fingers|hand|raised|splayed|stop
270b 0	raised hand	5|five|hand|high|raised|stop
1f596 0	vulcan salute	finger|hand|hands|salute|vulcan
1faf1 0	rightwards hand	hand|handshake|hold|reach|right|rightward|rightwards|shake
1faf2 0	leftwards hand	hand|handshake|hold|left|leftward|leftwards|reach|shake
1faf3 0	palm down hand	dismiss|down|drop|dropped|hand|palm|pick|shoo|up
1faf4 0	palm up hand	beckon|catch|come|hand|hold|know|lift|me|offer|palm|tell
1faf7 0	leftwards pushing hand	block|five|halt|hand|high|hold|leftward|leftwards|pause|push|pushing|refuse|slap|stop|wait
1faf8 0	rightwards pushing hand	block|five|halt|hand|high|hold|pause|push|pushing|refuse|rightward|rightwards|slap|stop|wait
1f44c 0	OK hand	awesome|bet|dope|fleek|fosho|got|gotcha|hand|legit|ok|okay|pinch|rad|sure|sweet|three
1f90c 0	pinched fingers	fingers|gesture|hand|hold|huh|interrogation|patience|pinched|relax|sarcastic|ugh|what|zip
1f90f 0	pinching hand	amount|bit|fingers|hand|little|pinching|small|sort
270c 0	victory hand	hand|peace|v|victory
1f91e 0	crossed fingers	cross|crossed|finger|fingers|hand|luck
1faf0 0	hand with index finger and thumb crossed	<3|crossed|expensive|finger|hand|heart|index|love|money|snap|thumb
1f91f 0	love-you gesture	fingers|gesture|hand|ily|love|love-you|three|you
1f918 0	sign of the horns	finger|hand|horns|rock-on|sign
1f919 0	call me hand	call|hand|hang|loose|me|shaka
1f448 0	backhand index pointing left	backhand|finger|hand|index|left|point|pointing
1f449 0	backhand index pointing right	backhand|finger|hand|index|point|pointing|right
1f446 0	backhand index pointing up	backhand|finger|hand|index|point|pointing|up
1f595 0	middle finger	finger|hand|middle
1f447 0	backhand index pointing down	backhand|down|finger|hand|index|point|pointing
261d 0	index pointing up	finger|hand|index|point|pointing|this|up
1faf5 0	index pointing at the viewer	at|finger|hand|index|pointing|poke|viewer|you
1f44d 0	thumbs up	+1|good|hand|like|thumb|up|yes
1f44e 0	thumbs down	-1|bad|dislike|down|good|hand|no|nope|thumb|thumbs
270a 0	raised fist	clenched|fist|hand|punch|raised|solidarity
1f44a 0	oncoming fist	absolutely|agree|boom|bro|bruh|bump|clenched|correct|fist|hand|knuckle|oncoming|pound|punch|rock|ttyl
1f91b 0	left-facing fist	fist|left-facing|leftwards
1f91c 0	right-facing fist	fist|right-facing|rightwards
1f44f 0	clapping hands	applause|approval|awesome|clap|congrats|congratulations|excited|good|great|hand|homie|job|nice|prayed|well|yay
1f64c 0	raising hands	celebration|gesture|hand|hands|hooray|praise|raised|raising
1faf6 0	heart hands	<3|hands|heart|love|you
1f450 0	open hands	hand|hands|hug|jazz|open|swerve
1f932 0	palms up together	cupped|dua|hands|palms|pray|prayer|together|up|wish
1f91d 0	handshake	agreement|deal|hand|meeting|shake
1f64f 0	folded hands	appreciate|ask|beg|blessed|bow|cmon|five|folded|gesture|hand|high|please|pray|thanks|thx
270d 0	writing hand	hand|write|writing
1f485 0	nail polish	bored|care|cosmetics|done|makeup|manicure|nail|polish|whatever
1f933 0	selfie	camera|phone
1f4aa 0	flexed biceps	arm|beast|bench|biceps|bodybuilder|bro|curls|flex|gains|gym|jacked|muscle|press|ripped|strong|weightlift
1f9be	mechanical arm	accessibility|arm|mechanical|prosthetic
1f9bf	mechanical leg	accessibility|leg|mechanical|prosthetic
1f9b5 0	leg	bent|foot|kick|knee|limb
1f9b6 0	foot	ankle|feet|kick|stomp
1f442 0	ear	body|ears|hear|hearing|listen|listening|sound
1f9bb 0	ear with hearing aid	accessibility|aid|ear|hard|hearing
1f443 0	nose	body|noses|nosey|odor|smell|smells
1f9e0	brain	intelligent|smart
1fac0	anatomical heart	anatomical|beat|cardiology|heart|heartbeat|organ|pulse|real|red
1fac1	lungs	breath|breathe|exhalation|inhalation|lung|organ|respiration
1f9b7	tooth	dentist|pearly|teeth|white
1f9b4	bone	bones|dog|skeleton|wishbone
1f440	eyes	body|eye|face|googly|look|looking|omg|peep|see|seeing
1f441	eye	1|body|one
1f445	tongue	body|lick|slurp
1f444	mouth	beauty|body|kiss|kissing|lips|lipstick
1fae6	biting lip	anxious|bite|biting|fear|flirt|flirting|kiss|lip|lipstick|nervous|sexy|uncomfortable|worried|worry
1f476 0	baby	babies|children|goo|infant|newborn|pregnant|young
1f9d2 0	child	bright-eyed|grandchild|kid|young|younger
1f466 0	boy	bright-eyed|child|grandson|kid|son|young|younger
1f467 0	girl	bright-eyed|child|daughter|granddaughter|kid|virgo|young|younger|zodiac
1f9d1 0	person	adult
1f471 0	person: blond hair	blond|blond-haired|human|person
1f468 0	man	adult|bro
1f9d4 0	person: beard	beard|bearded|person|whiskers
1f9d4 0 200d 2642 fe0f	man: beard	beard|bearded|man|whiskers
1f9d4 0 200d 2640 fe0f	woman: beard	beard|bearded|whiskers|woman
1f468 0 200d 1f9b0	man: red hair	adult|bro|man|red hair
1f468 0 200d 1f9b1	man: curly hair	adult|bro|curly hair|man
1f468 0 200d 1f9b3	man: white hair	adult|bro|man|white hair
1f468 0 200d 1f9b2	man: bald	adult|bald|bro|man
1f469 0	woman	adult|lady
1f469 0 200d 1f9b0	woman: red hair	adult|lady|red hair|woman
1f9d1 0 200d 1f9b0	person: red hair	adult|person|red hair
1f469 0 200d 1f9b1	woman: curly hair	adult|curly hair|lady|woman
1f9d1 0 200d 1f9b1	person: curly hair	adult|curly hair|person
1f469 0 200d 1f9b3	woman: white hair	adult|lady|white hair|woman
1f9d1 0 200d 1f9b3	person: white hair	adult|person|white hair
1f469 0 200d 1f9b2	woman: bald	adult|bald|lady|woman
1f9d1 0 200d 1f9b2	person: bald	adult|bald|person
1f471 0 200d 2640 fe0f	woman: blond hair	blond|blond-haired|blonde|hair|woman
1f471 0 200d 2642 fe0f	man: blond hair	blond|blond-haired|hair|man
1f9d3 0	older person	adult|elderly|grandparent|old|person|wise
1f474 0	old man	adult|bald|elderly|gramps|grandfather|grandpa|man|old|wise
1f475 0	old woman	adult|elderly|grandma|grandmother|granny|lady|old|wise|woman
1f64d 0	person frowning	annoyed|disappointed|disgruntled|disturbed|frown|frowning|frustrated|gesture|irritated|person|upset
1f64d 0 200d 2642 fe0f	man frowning	annoyed|disappointed|disgruntled|disturbed|frown|frowning|frustrated|gesture|irritated|man|upset
1f64d 0 200d 2640 fe0f	woman frowning	annoyed|disappointed|disgruntled|disturbed|frown|frowning|frustrated|gesture|irritated|upset|woman
1f64e 0	person pouting	disappointed|downtrodden|frown|grimace|person|pouting|scowl|sulk|upset|whine
1f64e 0 200d 2642 fe0f	man pouting	disappointed|downtrodden|frown|grimace|man|pouting|scowl|sulk|upset|whine
1f64e 0 200d 2640 fe0f	woman pouting	disappointed|downtrodden|frown|grimace|pouting|scowl|sulk|upset|whine|woman
1f645 0	person gesturing NO	forbidden|gesture|hand|no|not|person|prohibit
1f645 0 200d 2642 fe0f	man gesturing NO	forbidden|gesture|hand|man|no|not|prohibit
1f645 0 200d 2640 fe0f	woman gesturing NO	forbidden|gesture|hand|no|not|prohibit|woman
1f646 0	person gesturing OK	exercise|gesture|gesturing|hand|ok|omg|person
1f646 0 200d 2642 fe0f	man gesturing OK	exercise|gesture|gesturing|hand|man|ok|omg
1f646 0 200d 2640 fe0f	woman gesturing OK	exercise|gesture|gesturing|hand|ok|omg|woman
1f481 0	person tipping hand	fetch|flick|flip|gossip|hand|person|sarcasm|sarcastic|sassy|seriously|tipping|whatever
1f481 0 200d 2642 fe0f	man tipping hand	fetch|flick|flip|gossip|hand|man|sarcasm|sarcastic|sassy|seriously|tipping|whatever
1f481 0 200d 2640 fe0f	woman tipping hand	fetch|flick|flip|gossip|hand|sarcasm|sarcastic|sassy|seriously|tipping|whatever|woman
1f64b 0	person raising hand	gesture|hand|here|know|me|person|pick|question|raise|raising
1f64b 0 200d 2642 fe0f	man raising hand	gesture|hand|here|know|man|me|pick|question|raise|raising
1f64b 0 200d 2640 fe0f	woman raising hand	gesture|hand|here|know|me|pick|question|raise|raising|woman
1f9cf 0	deaf person	accessibility|deaf|ear|gesture|hear|person
1f9cf 0 200d 2642 fe0f	deaf man	accessibility|deaf|ear|gesture|hear|man
1f9cf 0 200d 2640 fe0f	deaf woman	accessibility|deaf|ear|gesture|hear|woman
1f647 0	person bowing	apology|ask|beg|bow|bowing|favor|forgive|gesture|meditate|meditation|person|pity|regret|sorry
1f647 0 200d 2642 fe0f	man bowing	apology|ask|beg|bow|bowing|favor|forgive|gesture|man|meditate|meditation|pity|regret|sorry
1f647 0 200d 2640 fe0f	woman bowing	apology|ask|beg|bow|bowing|favor|forgive|gesture|meditate|meditation|pity|regret|sorry|woman
1f926 0	person facepalming	again|bewilder|disbelief|exasperation|facepalm|no|not|oh|omg|person|shock|smh
1f926 0 200d 2642 fe0f	man facepalming	again|bewilder|disbelief|exasperation|facepalm|man|no|not|oh|omg|shock|smh
1f926 0 200d 2640 fe0f	woman facepalming	again|bewilder|disbelief|exasperation|facepalm|no|not|oh|omg|shock|smh|woman
1f937 0	person shrugging	doubt|dunno|guess|idk|ignorance|indifference|knows|maybe|person|shrug|shrugging|whatever|who
1f937 0 200d 2642 fe0f	man shrugging	doubt|dunno|guess|idk|ignorance|indifference|knows|man|maybe|shrug|shrugging|whatever|who
1f937 0 200d 2640 fe0f	woman shrugging	doubt|dunno|guess|idk|ignorance|indifference|knows|maybe|shrug|shrugging|whatever|who|woman
1f9d1 0 200d 2695 fe0f	health worker	doctor|health|healthcare|nurse|therapist|worker
1f468 0 200d 2695 fe0f	man health worker	doctor|health|healthcare|man|nurse|therapist|worker
1f469 0 200d 2695 fe0f	woman health worker	doctor|health|healthcare|nurse|therapist|woman|worker
1f9d1 0 200d 1f393	student	graduate
1f468 0 200d 1f393	man student	graduate|man|student
1f469 0 200d 1f393	woman student	graduate|student|woman
1f9d1 0 200d 1f3eb	teacher	instructor|lecturer|professor
1f468 0 200d 1f3eb	man teacher	instructor|lecturer|man|professor|teacher
1f469 0 200d 1f3eb	woman teacher	instructor|lecturer|professor|teacher|woman
1f9d1 0 200d 2696 fe0f	judge	justice|law|scales
1f468 0 200d 2696 fe0f	man judge	judge|justice|law|man|scales
1f469 0 200d 2696 fe0f	woman judge	judge|justice|law|scales|woman
1f9d1 0 200d 1f33e	farmer	gardener|rancher
1f468 0 200d 1f33e	man farmer	farmer|gardener|man|rancher
1f469 0 200d 1f33e	woman farmer	farmer|gardener|rancher|woman
1f9d1 0 200d 1f373	cook	chef
1f468 0 200d 1f373	man cook	chef|cook|man
1f469 0 200d 1f373	woman cook	chef|cook|woman
1f9d1 0 200d 1f527	mechanic	electrician|plumber|tradesperson
1f468 0 200d 1f527	man mechanic	electrician|man|mechanic|plumber|tradesperson
1f469 0 200d 1f527	woman mechanic	electrician|mechanic|plumber|tradesperson|woman
1f9d1 0 200d 1f3ed	factory worker	assembly|factory|industrial|worker
1f468 0 200d 1f3ed	man factory worker	assembly|factory|industrial|man|worker
1f469 0 200d 1f3ed	woman factory worker	assembly|factory|industrial|woman|worker
1f9d1 0 200d 1f4bc	office worker	architect|business|manager|office|white-collar|worker
1f468 0 200d 1f4bc	man office worker	architect|business|man|manager|office|white-collar|worker
1f469 0 200d 1f4bc	woman office worker	architect|business|manager|office|white-collar|woman|worker
1f9d1 0 200d 1f52c	scientist	biologist|chemist|engineer|mathematician|physicist
1f468 0 200d 1f52c	man scientist	biologist|chemist|engineer|man|mathematician|physicist|scientist
1f469 0 200d 1f52c	woman scientist	biologist|chemist|engineer|mathematician|physicist|scientist|woman
1f9d1 0 200d 1f4bb	technologist	coder|computer|developer|inventor|software
1f468 0 200d 1f4bb	man technologist	coder|computer|developer|inventor|man|software|technologist
1f469 0 200d 1f4bb	woman technologist	coder|computer|developer|inventor|software|technologist|woman
1f9d1 0 200d 1f3a4	singer	actor|entertainer|rock|rockstar|star
1f468 0 200d 1f3a4	man singer	actor|entertainer|man|rock|rockstar|singer|star
1f469 0 200d 1f3a4	woman singer	actor|entertainer|rock|rockstar|singer|star|woman
1f9d1 0 200d 1f3a8	artist	palette
1f468 0 200d 1f3a8	man artist	artist|man|palette
1f469 0 200d 1f3a8	woman artist	artist|palette|woman
1f9d1 0 200d 2708 fe0f	pilot	plane
1f468 0 200d 2708 fe0f	man pilot	man|pilot|plane
1f469 0 200d 2708 fe0f	woman pilot	pilot|plane|woman
1f9d1 0 200d 1f680	astronaut	rocket|space
1f468 0 200d 1f680	man astronaut	astronaut|man|rocket|space
1f469 0 200d 1f680	woman astronaut	astronaut|rocket|space|woman
1f9d1 0 200d 1f692	firefighter	fire|firetruck
1f468 0 200d 1f692	man firefighter	fire|firefighter|firetruck|man
1f469 0 200d 1f692	woman firefighter	fire|firefighter|firetruck|woman
1f46e 0	police officer	apprehend|arrest|citation|cop|law|officer|over|police|pulled|undercover
1f46e 0 200d 2642 fe0f	man police officer	apprehend|arrest|citation|cop|law|man|officer|over|police|pulled|undercover
1f46e 0 200d 2640 fe0f	woman police officer	apprehend|arrest|citation|cop|law|officer|over|police|pulled|undercover|woman
1f575 0	detective	sleuth|spy
1f575 0 200d 2642 fe0f	man detective	detective|man|sleuth|spy
1f575 0 200d 2640 fe0f	woman detective	detective|sleuth|spy|woman
1f482 0	guard	buckingham|helmet|london|palace
1f482 0 200d 2642 fe0f	man guard	buckingham|guard|helmet|london|man|palace
1f482 0 200d 2640 fe0f	woman guard	buckingham|guard|helmet|london|palace|woman
1f977 0	ninja	assassin|fight|fighter|hidden|person|secret|skills|sly|soldier|stealth|war
1f477 0	construction worker	build|construction|fix|hardhat|hat|man|person|rebuild|remodel|repair|work|worker
1f477 0 200d 2642 fe0f	man construction worker	build|construction|fix|hardhat|hat|man|rebuild|remodel|repair|work|worker
1f477 0 200d 2640 fe0f	woman construction worker	build|construction|fix|hardhat|hat|man|rebuild|remodel|repair|woman|work|worker
1fac5 0	person with crown	crown|monarch|noble|person|regal|royal|royalty
1f934 0	prince	crown|fairy|fairytale|fantasy|king|royal|royalty|tale
1f478 0	princess	crown|fairy|fairytale|fantasy|queen|royal|royalty|tale
1f473 0	person wearing turban	person|turban|wearing
1f473 0 200d 2642 fe0f	man wearing turban	man|turban|wearing
1f473 0 200d 2640 fe0f	woman wearing turban	turban|wearing|woman
1f472 0	person with skullcap	cap|chinese|gua|guapi|hat|mao|person|pi|skullcap
1f9d5 0	woman with headscarf	bandana|head|headscarf|hijab|kerchief|mantilla|tichel|woman
1f935 0	person in tuxedo	formal|person|tuxedo|wedding
1f935 0 200d 2642 fe0f	man in tuxedo	formal|groom|man|tuxedo|wedding
1f935 0 200d 2640 fe0f	woman in tuxedo	formal|tuxedo|wedding|woman
1f470 0	person with veil	person|veil|wedding
1f470 0 200d 2642 fe0f	man with veil	man|veil|wedding
1f470 0 200d 2640 fe0f	woman with veil	bride|veil|wedding|woman
1f930 0	pregnant woman	pregnant|woman
1fac3 0	pregnant man	belly|bloated|full|man|overeat|pregnant
1fac4 0	pregnant person	belly|bloated|full|overeat|person|pregnant|stuffed
1f931 0	breast-feeding	baby|breast|feeding|mom|mother|nursing|woman
1f469 0 200d 1f37c	woman feeding baby	baby|feed|feeding|mom|mother|nanny|newborn|nursing|woman
1f468 0 200d 1f37c	man feeding baby	baby|dad|father|feed|feeding|man|nanny|newborn|nursing
1f9d1 0 200d 1f37c	person feeding baby	baby|feed|feeding|nanny|newborn|nursing|parent
1f47c 0	baby angel	angel|baby|church|face|fairy|fairytale|fantasy|tale
1f385 0	Santa Claus	celebration|christmas|claus|fairy|fantasy|father|holiday|merry|santa|tale|xmas
1f936 0	Mrs. Claus	celebration|christmas|claus|fairy|fantasy|holiday|merry|mother|mrs|santa|tale|xmas
1f9d1 0 200d 1f384	Mx Claus	celebration|christmas|claus|fairy|fantasy|holiday|merry|mx|santa|tale|xmas
1f9b8 0	superhero	good|hero|superpower
1f9b8 0 200d 2642 fe0f	man superhero	good|hero|man|superhero|superpower
1f9b8 0 200d 2640 fe0f	woman superhero	good|hero|heroine|superhero|superpower|woman
1f9b9 0	supervillain	bad|criminal|evil|superpower|villain
1f9b9 0 200d 2642 fe0f	man supervillain	bad|criminal|evil|man|superpower|supervillain|villain
1f9b9 0 200d 2640 fe0f	woman supervillain	bad|criminal|evil|superpower|supervillain|villain|woman
1f9d9 0	mage	fantasy|magic|play|sorcerer|sorceress|sorcery|spell|summon|witch|wizard
1f9d9 0 200d 2642 fe0f	man mage	fantasy|mage|magic|man|play|sorcerer|sorceress|sorcery|spell|summon|witch|wizard
1f9d9 0 200d 2640 fe0f	woman mage	fantasy|mage|magic|play|sorcerer|sorceress|sorcery|spell|summon|witch|wizard|woman
1f9da 0	fairy	fairytale|fantasy|myth|person|pixie|tale|wings
1f9da 0 200d 2642 fe0f	man fairy	fairy|fairytale|fantasy|man|myth|oberon|person|pixie|puck|tale|wings
1f9da 0 200d 2640 fe0f	woman fairy	fairy|fairytale|fantasy|myth|person|pixie|tale|titania|wings|woman
1f9db 0	vampire	blood|dracula|fangs|halloween|scary|supernatural|teeth|undead
1f9db 0 200d 2642 fe0f	man vampire	blood|fangs|halloween|man|scary|supernatural|teeth|undead|vampire
1f9db 0 200d 2640 fe0f	woman vampire	blood|fangs|halloween|scary|supernatural|teeth|undead|vampire|woman
1f9dc 0	merperson	creature|fairytale|folklore|ocean|sea|siren|trident
1f9dc 0 200d 2642 fe0f	merman	creature|fairytale|folklore|neptune|ocean|poseidon|sea|siren|trident|triton
1f9dc 0 200d 2640 fe0f	mermaid	creature|fairytale|folklore|merwoman|ocean|sea|siren|trident
1f9dd 0	elf	elves|enchantment|fantasy|folklore|magic|magical|myth
1f9dd 0 200d 2642 fe0f	man elf	elf|elves|enchantment|fantasy|folklore|magic|magical|man|myth
1f9dd 0 200d 2640 fe0f	woman elf	elf|elves|enchantment|fantasy|folklore|magic|magical|myth|woman
1f9de	genie	djinn|fantasy|jinn|lamp|myth|rub|wishes
1f9de 200d 2642 fe0f	man genie	djinn|fantasy|genie|jinn|lamp|man|myth|rub|wishes
1f9de 200d 2640 fe0f	woman genie	djinn|fantasy|genie|jinn|lamp|myth|rub|wishes|woman
1f9df	zombie	apocalypse|dead|halloween|horror|scary|undead|walking
1f9df 200d 2642 fe0f	man zombie	apocalypse|dead|halloween|horror|man|scary|undead|walking|zombie
1f9df 200d 2640 fe0f	woman zombie	apocalypse|dead|halloween|horror|scary|undead|walking|woman|zombie
1f9cc	troll	fairy|fantasy|monster|tale|trolling
1fac8	hairy creature	bigfoot|cryptid|forest|giant|hairy|sasquatch|woodwose|yeti
1f486 0	person getting massage	face|getting|headache|massage|person|relax|relaxing|salon|soothe|spa|tension|therapy|treatment
1f486 0 200d 2642 fe0f	man getting massage	face|getting|headache|man|massage|relax|relaxing|salon|soothe|spa|tension|therapy|treatment
1f486 0 200d 2640 fe0f	woman getting massage	face|getting|headache|massage|relax|relaxing|salon|soothe|spa|tension|therapy|treatment|woman
1f487 0	person getting haircut	barber|beauty|chop|cosmetology|cut|groom|hair|haircut|parlor|person|shears|style
1f487 0 200d 2642 fe0f	man getting haircut	barber|beauty|chop|cosmetology|cut|groom|hair|haircut|man|parlor|person|shears|style
1f487 0 200d 2640 fe0f	woman getting haircut	barber|beauty|chop|cosmetology|cut|groom|hair|haircut|parlor|person|shears|style|woman
1f6b6 0	person walking	amble|gait|hike|man|pace|pedestrian|person|stride|stroll|walk|walking
1f6b6 0 200d 2642 fe0f	man walking	amble|gait|hike|man|pace|pedestrian|stride|stroll|walk|walking
1f6b6 0 200d 2640 fe0f	woman walking	amble|gait|hike|man|pace|pedestrian|stride|stroll|walk|walking|woman
1f6b6 0 200d 27a1 fe0f	person walking: facing right	amble|facing|gait|hike|man|pace|pedestrian|person|right|stride|stroll|walk|walking
1f6b6 0 200d 2640 fe0f 200d 27a1 fe0f	woman walking: facing right	amble|facing|gait|hike|man|pace|pedestrian|right|stride|stroll|walk|walking|woman
1f6b6 0 200d 2642 fe0f 200d 27a1 fe0f	man walking: facing right	amble|facing|gait|hike|man|pace|pedestrian|right|stride|stroll|walk|walking
1f9cd 0	person standing	person|stand|standing
1f9cd 0 200d 2642 fe0f	man standing	man|stand|standing
1f9cd 0 200d 2640 fe0f	woman standing	stand|standing|woman
1f9ce 0	person kneeling	kneel|kneeling|knees|person
1f9ce 0 200d 2642 fe0f	man kneeling	kneel|kneeling|knees|man
1f9ce 0 200d 2640 fe0f	woman kneeling	kneel|kneeling|knees|woman
1f9ce 0 200d 27a1 fe0f	person kneeling: facing right	facing|kneel|kneeling|knees|person|right
1f9ce 0 200d 2640 fe0f 200d 27a1 fe0f	woman kneeling: facing right	facing|kneel|kneeling|knees|right|woman
1f9ce 0 200d 2642 fe0f 200d 27a1 fe0f	man kneeling: facing right	facing|kneel|kneeling|knees|man|right
1f9d1 0 200d 1f9af	person with white cane	accessibility|blind|cane|person|probing|white
1f9d1 0 200d 1f9af 200d 27a1 fe0f	person with white cane: facing right	accessibility|blind|cane|facing|person|probing|right|white
1f468 0 200d 1f9af	man with white cane	accessibility|blind|cane|man|probing|white
1f468 0 200d 1f9af 200d 27a1 fe0f	man with white cane: facing right	accessibility|blind|cane|facing|man|probing|right|white
1f469 0 200d 1f9af	woman with white cane	accessibility|blind|cane|probing|white|woman
1f469 0 200d 1f9af 200d 27a1 fe0f	woman with white cane: facing right	accessibility|blind|cane|facing|probing|right|white|woman
1f9d1 0 200d 1f9bc	person in motorized wheelchair	accessibility|motorized|person|wheelchair
1f9d1 0 200d 1f9bc 200d 27a1 fe0f	person in motorized wheelchair: facing right	accessibility|facing|motorized|person|right|wheelchair
1f468 0 200d 1f9bc	man in motorized wheelchair	accessibility|man|motorized|wheelchair
1f468 0 200d 1f9bc 200d 27a1 fe0f	man in motorized wheelchair: facing right	accessibility|facing|man|motorized|right|wheelchair
1f469 0 200d 1f9bc	woman in motorized wheelchair	accessibility|motorized|wheelchair|woman
1f469 0 200d 1f9bc 200d 27a1 fe0f	woman in motorized wheelchair: facing right	accessibility|facing|motorized|right|wheelchair|woman
1f9d1 0 200d 1f9bd	person in manual wheelchair	accessibility|manual|person|wheelchair
1f9d1 0 200d 1f9bd 200d 27a1 fe0f	person in manual wheelchair: facing right	accessibility|facing|manual|person|right|wheelchair
1f468 0 200d 1f9bd	man in manual wheelchair	accessibility|man|manual|wheelchair
1f468 0 200d 1f9bd 200d 27a1 fe0f	man in manual wheelchair: facing right	accessibility|facing|man|manual|right|wheelchair
1f469 0 200d 1f9bd	woman in manual wheelchair	accessibility|manual|wheelchair|woman
1f469 0 200d 1f9bd 200d 27a1 fe0f	woman in manual wheelchair: facing right	accessibility|facing|manual|right|wheelchair|woman
1f3c3 0	person running	fast|hurry|marathon|move|person|quick|race|racing|run|rush|speed
1f3c3 0 200d 2642 fe0f	man running	fast|hurry|man|marathon|move|quick|race|racing|run|rush|speed
1f3c3 0 200d 2640 fe0f	woman running	fast|hurry|marathon|move|quick|race|racing|run|rush|speed|woman
1f3c3 0 200d 27a1 fe0f	person running: facing right	facing|fast|hurry|marathon|move|person|quick|race|racing|right|run|rush|speed
1f3c3 0 200d 2640 fe0f 200d 27a1 fe0f	woman running: facing right	facing|fast|hurry|marathon|move|quick|race|racing|right|run|rush|speed|woman
1f3c3 0 200d 2642 fe0f 200d 27a1 fe0f	man running: facing right	facing|fast|hurry|man|marathon|move|quick|race|racing|right|run|rush|speed
1f9d1 0 200d 1fa70	ballet dancer	ballet|dancer
1f483 0	woman dancing	dance|dancer|dancing|elegant|festive|flair|flamenco|groove|let’s|salsa|tango|woman
1f57a 0	man dancing	dance|dancer|dancing|elegant|festive|flair|flamenco|groove|let’s|man|salsa|tango
1f574 0	person in suit levitating	business|levitating|person|suit
1f46f 0	people with bunny ears	bestie|bff|bunny|counterpart|dancer|double|ear|identical|pair|party|partying|people|soulmate|twin|twinsies
1f468 0 200d 1f430 200d 1f468 0	men with bunny ears	bestie|bff|bunny|counterpart|dancer|double|ear|identical|men|pair|party|partying|people|soulmate|twin|twinsies
1f469 0 200d 1f430 200d 1f469 0	women with bunny ears	bestie|bff|bunny|counterpart|dancer|double|ear|identical|pair|party|partying|people|soulmate|twin|twinsies|women
1f9d6 0	person in steamy room	day|luxurious|pamper|person|relax|room|sauna|spa|steam|steambath|unwind
1f9d6 0 200d 2642 fe0f	man in steamy room	day|luxurious|man|pamper|relax|room|sauna|spa|steam|steambath|unwind
1f9d6 0 200d 2640 fe0f	woman in steamy room	day|luxurious|pamper|relax|room|sauna|spa|steam|steambath|unwind|woman
1f9d7 0	person climbing	climb|climber|climbing|mountain|person|rock|scale|up
1f9d7 0 200d 2642 fe0f	man climbing	climb|climber|climbing|man|mountain|rock|scale|up
1f9d7 0 200d 2640 fe0f	woman climbing	climb|climber|climbing|mountain|rock|scale|up|woman
1f93a	person fencing	fencer|fencing|person|sword
1f3c7 0	horse racing	horse|jockey|racehorse|racing|riding|sport
26f7	skier	ski|snow
1f3c2 0	snowboarder	ski|snow|snowboard|sport
1f3cc 0	person golfing	ball|birdie|caddy|driving|golf|golfing|green|person|pga|putt|range|tee
1f3cc 0 200d 2642 fe0f	man golfing	ball|birdie|caddy|driving|golf|golfing|green|man|pga|putt|range|tee
1f3cc 0 200d 2640 fe0f	woman golfing	ball|birdie|caddy|driving|golf|golfing|green|pga|putt|range|tee|woman
1f3c4 0	person surfing	beach|ocean|person|sport|surf|surfer|surfing|swell|waves
1f3c4 0 200d 2642 fe0f	man surfing	beach|man|ocean|sport|surf|surfer|surfing|swell|waves
1f3c4 0 200d 2640 fe0f	woman surfing	beach|ocean|person|sport|surf|surfer|surfing|swell|waves
1f6a3 0	person rowing boat	boat|canoe|cruise|fishing|lake|oar|paddle|person|raft|river|row|rowboat|rowing
1f6a3 0 200d 2642 fe0f	man rowing boat	boat|canoe|cruise|fishing|lake|man|oar|paddle|raft|river|row|rowboat|rowing
1f6a3 0 200d 2640 fe0f	woman rowing boat	boat|canoe|cruise|fishing|lake|oar|paddle|raft|river|row|rowboat|rowing|woman
1f3ca 0	person swimming	freestyle|person|sport|swim|swimmer|swimming|triathlon
1f3ca 0 200d 2642 fe0f	man swimming	freestyle|man|sport|swim|swimmer|swimming|triathlon
1f3ca 0 200d 2640 fe0f	woman swimming	freestyle|man|sport|swim|swimmer|swimming|triathlon
26f9 0	person bouncing ball	athletic|ball|basketball|bouncing|championship|dribble|net|person|player|throw
26f9 0 200d 2642 fe0f	man bouncing ball	athletic|ball|basketball|bouncing|championship|dribble|man|net|player|throw
26f9 0 200d 2640 fe0f	woman bouncing ball	athletic|ball|basketball|bouncing|championship|dribble|net|player|throw|woman
1f3cb 0	person lifting weights	barbell|bodybuilder|deadlift|lifter|lifting|person|powerlifting|weight|weightlifter|weights|workout
1f3cb 0 200d 2642 fe0f	man lifting weights	barbell|bodybuilder|deadlift|lifter|lifting|man|powerlifting|weight|weightlifter|weights|workout
1f3cb 0 200d 2640 fe0f	woman lifting weights	barbell|bodybuilder|deadlift|lifter|lifting|powerlifting|weight|weightlifter|weights|woman|workout
1f6b4 0	person biking	bicycle|bicyclist|bike|biking|cycle|cyclist|person|riding|sport
1f6b4 0 200d 2642 fe0f	man biking	bicycle|bicyclist|bike|biking|cycle|cyclist|man|riding|sport
1f6b4 0 200d 2640 fe0f	woman biking	bicycle|bicyclist|bike|biking|cycle|cyclist|riding|sport|woman
1f6b5 0	person mountain biking	bicycle|bicyclist|bike|biking|cycle|cyclist|mountain|person|riding|sport
1f6b5 0 200d 2642 fe0f	man mountain biking	bicycle|bicyclist|bike|biking|cycle|cyclist|man|mountain|riding|sport
1f6b5 0 200d 2640 fe0f	woman mountain biking	bicycle|bicyclist|bike|biking|cycle|cyclist|mountain|riding|sport|woman
1f938 0	person cartwheeling	active|cartwheel|cartwheeling|excited|flip|gymnastics|happy|person|somersault
1f938 0 200d 2642 fe0f	man cartwheeling	active|cartwheel|cartwheeling|excited|flip|gymnastics|happy|man|somersault
1f938 0 200d 2640 fe0f	woman cartwheeling	active|cartwheel|cartwheeling|excited|flip|gymnastics|happy|somersault|woman
1f93c 0	people wrestling	combat|duel|grapple|people|ring|tournament|wrestle|wrestling
1f468 0 200d 1faef 200d 1f468 0	men wrestling	combat|duel|grapple|men|ring|tournament|wrestle|wrestling
1f469 0 200d 1faef 200d 1f469 0	women wrestling	combat|duel|grapple|ring|tournament|women|wrestle|wrestling
1f93d 0	person playing water polo	person|playing|polo|sport|swimming|water|waterpolo
1f93d 0 200d 2642 fe0f	man playing water polo	man|playing|polo|sport|swimming|water|waterpolo
1f93d 0 200d 2640 fe0f	woman playing water polo	playing|polo|sport|swimming|water|waterpolo|woman
1f93e 0	person playing handball	athletics|ball|catch|chuck|handball|hurl|lob|person|pitch|playing|sport|throw|toss
1f93e 0 200d 2642 fe0f	man playing handball	athletics|ball|catch|chuck|handball|hurl|lob|man|pitch|playing|sport|throw|toss
1f93e 0 200d 2640 fe0f	woman playing handball	athletics|ball|catch|chuck|handball|hurl|lob|pitch|playing|sport|throw|toss|woman
1f939 0	person juggling	act|balance|balancing|handle|juggle|juggling|manage|multitask|person|skill
1f939 0 200d 2642 fe0f	man juggling	act|balance|balancing|handle|juggle|juggling|man|manage|multitask|skill
1f939 0 200d 2640 fe0f	woman juggling	act|balance|balancing|handle|juggle|juggling|manage|multitask|skill|woman
1f9d8 0	person in lotus position	cross|legged|legs|lotus|meditation|peace|person|position|relax|serenity|yoga|yogi|zen
1f9d8 0 200d 2642 fe0f	man in lotus position	cross|legged|legs|lotus|man|meditation|peace|position|relax|serenity|yoga|yogi|zen
1f9d8 0 200d 2640 fe0f	woman in lotus position	cross|legged|legs|lotus|meditation|peace|position|relax|serenity|woman|yoga|yogi|zen
1f6c0 0	person taking bath	bath|bathtub|person|taking|tub
1f6cc 0	person in bed	bed|bedtime|good|goodnight|hotel|nap|night|person|sleep|tired|zzz
1f9d1 0 200d 1f91d 200d 1f9d1 0	people holding hands	bae|bestie|bff|couple|dating|flirt|friends|hand|hold|people|twins
1f46d 0	women holding hands	bae|bestie|bff|couple|dating|flirt|friends|girls|hand|hold|sisters|twins|women
1f46b 0	woman and man holding hands	bae|bestie|bff|couple|dating|flirt|friends|hand|hold|man|twins|woman
1f46c 0	men holding hands	bae|bestie|bff|boys|brothers|couple|dating|flirt|friends|hand|hold|men|twins
1f48f 0	kiss	anniversary|babe|bae|couple|date|dating|heart|love|mwah|person|romance|together|xoxo
1f469 0 200d 2764 fe0f 200d 1f48b 200d 1f468 0	kiss: woman, man	anniversary|babe|bae|couple|date|dating|heart|kiss|love|man|mwah|person|romance|together|woman|xoxo
1f468 0 200d 2764 fe0f 200d 1f48b 200d 1f468 0	kiss: man, man	anniversary|babe|bae|couple|date|dating|heart|kiss|love|man|mwah|person|romance|together|xoxo
1f469 0 200d 2764 fe0f 200d 1f48b 200d 1f469 0	kiss: woman, woman	anniversary|babe|bae|couple|date|dating|heart|kiss|love|mwah|person|romance|together|woman|xoxo
1f491 0	couple with heart	anniversary|babe|bae|couple|dating|heart|kiss|love|person|relationship|romance|together|you
1f469 0 200d 2764 fe0f 200d 1f468 0	couple with heart: woman, man	anniversary|babe|bae|couple|dating|heart|kiss|love|man|person|relationship|romance|together|woman|you
1f468 0 200d 2764 fe0f 200d 1f468 0	couple with heart: man, man	anniversary|babe|bae|couple|dating|heart|kiss|love|man|person|relationship|romance|together|you
1f469 0 200d 2764 fe0f 200d 1f469 0	couple with heart: woman, woman	anniversary|babe|bae|couple|dating|heart|kiss|love|person|relationship|romance|together|woman|you
1f468 200d 1f469 200d 1f466	family: man, woman, boy	boy|child|family|man|woman
1f468 200d 1f469 200d 1f467	family: man, woman, girl	child|family|girl|man|woman
1f468 200d 1f469 200d 1f467 200d 1f466	family: man, woman, girl, boy	boy|child|family|girl|man|woman
1f468 200d 1f469 200d 1f466 200d 1f466	family: man, woman, boy, boy	boy|child|family|man|woman
1f468 200d 1f469 200d 1f467 200d 1f467	family: man, woman, girl, girl	child|family|girl|man|woman
1f468 200d 1f468 200d 1f466	family: man, man, boy	boy|child|family|man
1f468 200d 1f468 200d 1f467	family: man, man, girl	child|family|girl|man
1f468 200d 1f468 200d 1f467 200d 1f466	family: man, man, girl, boy	boy|child|family|girl|man
1f468 200d 1f468 200d 1f466 200d 1f466	family: man, man, boy, boy	boy|child|family|man
1f468 200d 1f468 200d 1f467 200d 1f467	family: man, man, girl, girl	child|family|girl|man
1f469 200d 1f469 200d 1f466	family: woman, woman, boy	boy|child|family|woman
1f469 200d 1f469 200d 1f467	family: woman, woman, girl	child|family|girl|woman
1f469 200d 1f469 200d 1f467 200d 1f466	family: woman, woman, girl, boy	boy|child|family|girl|woman
1f469 200d 1f469 200d 1f466 200d 1f466	family: woman, woman, boy, boy	boy|child|family|woman
1f469 200d 1f469 200d 1f467 200d 1f467	family: woman, woman, girl, girl	child|family|girl|woman
1f468 200d 1f466	family: man, boy	boy|child|family|man
1f468 200d 1f466 200d 1f466	family: man, boy, boy	boy|child|family|man
1f468 200d 1f467	family: man, girl	child|family|girl|man
1f468 200d 1f467 200d 1f466	family: man, girl, boy	boy|child|family|girl|man
1f468 200d 1f467 200d 1f467	family: man, girl, girl	child|family|girl|man
1f469 200d 1f466	family: woman, boy	boy|child|family|woman
1f469 200d 1f466 200d 1f466	family: woman, boy, boy	boy|child|family|woman
1f469 200d 1f467	family: woman, girl	child|family|girl|woman
1f469 200d 1f467 200d 1f466	family: woman, girl, boy	boy|child|family|girl|woman
1f469 200d 1f467 200d 1f467	family: woman, girl, girl	child|family|girl|woman
1f5e3	speaking head	face|head|silhouette|speak|speaking
1f464	bust in silhouette	bust|mysterious|shadow|silhouette
1f465	busts in silhouette	bff|bust|busts|everyone|friend|friends|people|silhouette
1fac2	people hugging	comfort|embrace|farewell|friendship|goodbye|hello|hug|hugging|love|people|thanks
1f46a	family	child
1f9d1 200d 1f9d1 200d 1f9d2	family: adult, adult, child	adult|child|family
1f9d1 200d 1f9d1 200d 1f9d2 200d 1f9d2	family: adult, adult, child, child	adult|child|family
1f9d1 200d 1f9d2	family: adult, child	adult|child|family
1f9d1 200d 1f9d2 200d 1f9d2	family: adult, child, child	adult|child|family
1f463	footprints	barefoot|clothing|footprint|omw|print|walk
1fac6	fingerprint	clue|crime|detective|forensics|identity|mystery|print|safety|trace
0	light skin tone	1–2|light|skin|tone|type
0	medium-light skin tone	3|medium-light|skin|tone|type
0	medium skin tone	4|medium|skin|tone|type
0	medium-dark skin tone	5|medium-dark|skin|tone|type
0	dark skin tone	6|dark|skin|tone|type
1f9b0	red hair	ginger|hair|red|redhead
1f9b1	curly hair	afro|curly|hair|ringlets
1f9b3	white hair	gray|hair|old|white
1f9b2	bald	chemotherapy|hair|hairless|no|shaven
1f435	monkey face	animal|banana|face|monkey
1f412	monkey	animal|banana
1f98d	gorilla	animal
1f9a7	orangutan	animal|ape|monkey
1f436	dog face	adorbs|animal|dog|face|pet|puppies|puppy
1f415	dog	animal|animals|dogs|pet
1f9ae	guide dog	accessibility|animal|blind|dog|guide
1f415 200d 1f9ba	service dog	accessibility|animal|assistance|dog|service
1f429	poodle	animal|dog|fluffy
1f43a	wolf	animal|face
1f98a	fox	animal|face
1f99d	raccoon	animal|curious|sly
1f431	cat face	animal|cat|face|kitten|kitty|pet
1f408	cat	animal|animals|cats|kitten|pet
1f408 200d 2b1b	black cat	animal|black|cat|feline|halloween|meow|unlucky
1f981	lion	alpha|animal|face|leo|mane|order|rawr|roar|safari|strong|zodiac
1f42f	tiger face	animal|big|cat|face|predator|tiger
1f405	tiger	animal|big|cat|predator|zoo
1f406	leopard	animal|big|cat|predator|zoo
1f434	horse face	animal|dressage|equine|face|farm|horse|horses
1face	moose	alces|animal|antlers|elk|mammal
1facf	donkey	animal|ass|burro|hinny|mammal|mule|stubborn
1f40e	horse	animal|equestrian|farm|racehorse|racing
1f984	unicorn	face
1f993	zebra	animal|stripe
1f98c	deer	animal
1f9ac	bison	animal|buffalo|herd|wisent
1f42e	cow face	animal|cow|face|farm|milk|moo
1f402	ox	animal|animals|bull|farm|taurus|zodiac
1f403	water buffalo	animal|buffalo|water|zoo
1f404	cow	animal|animals|farm|milk|moo
1f437	pig face	animal|bacon|face|farm|pig|pork
1f416	pig	animal|bacon|farm|pork|sow
1f417	boar	animal|pig
1f43d	pig nose	animal|face|farm|nose|pig|smell|snout
1f40f	ram	animal|aries|horns|male|sheep|zodiac|zoo
1f411	ewe	animal|baa|farm|female|fluffy|lamb|sheep|wool
1f410	goat	animal|capricorn|farm|milk|zodiac
1f42a	camel	animal|desert|dromedary|hump|one
1f42b	two-hump camel	animal|bactrian|camel|desert|hump|two|two-hump
1f999	llama	alpaca|animal|guanaco|vicuña|wool
1f992	giraffe	animal|spots
1f418	elephant	animal
1f9a3	mammoth	animal|extinction|large|tusk|wooly
1f98f	rhinoceros	animal
1f99b	hippopotamus	animal|hippo
1f42d	mouse face	animal|face|mouse
1f401	mouse	animal|animals
1f400	rat	animal
1f439	hamster	animal|face|pet
1f430	rabbit face	animal|bunny|face|pet|rabbit
1f407	rabbit	animal|bunny|pet
1f43f	chipmunk	animal|squirrel
1f9ab	beaver	animal|dam|teeth
1f994	hedgehog	animal|spiny
1f987	bat	animal|vampire
1f43b	bear	animal|face|grizzly|growl|honey
1f43b 200d 2744 fe0f	polar bear	animal|arctic|bear|polar|white
1f428	koala	animal|australia|bear|down|face|marsupial|under
1f43c	panda	animal|bamboo|face
1f9a5	sloth	lazy|slow
1f9a6	otter	animal|fishing|playful
1f9a8	skunk	animal|stink
1f998	kangaroo	animal|joey|jump|marsupial
1f9a1	badger	animal|honey|pester
1f43e	paw prints	feet|paw|paws|print|prints
1f983	turkey	bird|gobble|thanksgiving
1f414	chicken	animal|bird|ornithology
1f413	rooster	animal|bird|ornithology
1f423	hatching chick	animal|baby|bird|chick|egg|hatching
1f424	baby chick	animal|baby|bird|chick|ornithology
1f425	front-facing baby chick	animal|baby|bird|chick|front-facing|newborn|ornithology
1f426	bird	animal|ornithology
1f427	penguin	animal|antarctica|bird|ornithology
1f54a	dove	bird|fly|ornithology|peace
1f985	eagle	animal|bird|ornithology
1f986	duck	animal|bird|ornithology
1f9a2	swan	animal|bird|cygnet|duckling|ornithology|ugly
1f989	owl	animal|bird|ornithology|wise
1f9a4	dodo	animal|bird|extinction|large|ornithology
1fab6	feather	bird|flight|light|plumage
1f9a9	flamingo	animal|bird|flamboyant|ornithology|tropical
1f99a	peacock	animal|bird|colorful|ornithology|ostentatious|peahen|pretty|proud
1f99c	parrot	animal|bird|ornithology|pirate|talk
1fabd	wing	angelic|ascend|aviation|bird|fly|flying|heavenly|mythology|soar
1f426 200d 2b1b	black bird	animal|beak|bird|black|caw|corvid|crow|ornithology|raven|rook
1fabf	goose	animal|bird|duck|flock|fowl|gaggle|gander|geese|honk|ornithology|silly
1f426 200d 1f525	phoenix	ascend|ascension|emerge|fantasy|firebird|glory|immortal|rebirth|reincarnation|reinvent|renewal|revival|revive|rise|transform
1f438	frog	animal|face
1f40a	crocodile	animal|zoo
1f422	turtle	animal|terrapin|tortoise
1f98e	lizard	animal|reptile
1f40d	snake	animal|bearer|ophiuchus|serpent|zodiac
1f432	dragon face	animal|dragon|face|fairy|fairytale|tale
1f409	dragon	animal|fairy|fairytale|knights|tale
1f995	sauropod	brachiosaurus|brontosaurus|dinosaur|diplodocus
1f996	T-Rex	dinosaur|rex|t|t-rex|tyrannosaurus
1f433	spouting whale	animal|beach|face|ocean|spouting|whale
1f40b	whale	animal|beach|ocean
1f42c	dolphin	animal|beach|flipper|ocean
1facd	orca	marine|ocean|whale
1f9ad	seal	animal|lion|ocean|sea
1f41f	fish	animal|dinner|fishes|fishing|pisces|zodiac
1f420	tropical fish	animal|fish|fishes|tropical
1f421	blowfish	animal|fish
1f988	shark	animal|fish
1f419	octopus	animal|creature|ocean
1f41a	spiral shell	animal|beach|conch|sea|shell|spiral
1fab8	coral	change|climate|ocean|reef|sea
1fabc	jellyfish	animal|aquarium|burn|invertebrate|jelly|life|marine|ocean|ouch|plankton|sea|sting|stinger|tentacles
1f980	crab	cancer|zodiac
1f99e	lobster	animal|bisque|claws|seafood
1f990	shrimp	food|shellfish|small
1f991	squid	animal|food|mollusk
1f9aa	oyster	diving|pearl
1f40c	snail	animal|escargot|garden|nature|slug
1f98b	butterfly	insect|pretty
1f41b	bug	animal|garden|insect
1f41c	ant	animal|garden|insect
1f41d	honeybee	animal|bee|bumblebee|honey|insect|nature|spring
1fab2	beetle	animal|bug|insect
1f41e	lady beetle	animal|beetle|garden|insect|lady|ladybird|ladybug|nature
1f997	cricket	animal|bug|grasshopper|insect|orthoptera
1fab3	cockroach	animal|insect|pest|roach
1f577	spider	animal|insect
1f578	spider web	spider|web
1f982	scorpion	scorpio|scorpius|zodiac
1f99f	mosquito	bite|disease|fever|insect|malaria|pest|virus
1fab0	fly	animal|disease|insect|maggot|pest|rotting
1fab1	worm	animal|annelid|earthworm|parasite
1f9a0	microbe	amoeba|bacteria|science|virus
1f490	bouquet	anniversary|birthday|date|flower|love|plant|romance
1f338	cherry blossom	blossom|cherry|flower|plant|spring|springtime
1f4ae	white flower	flower|white
1fab7	lotus	beauty|buddhism|calm|flower|hinduism|peace|purity|serenity
1f3f5	rosette	plant
1f339	rose	beauty|elegant|flower|love|plant|red|valentine
1f940	wilted flower	dying|flower|wilted
1f33a	hibiscus	flower|plant
1f33b	sunflower	flower|outdoors|plant|sun
1f33c	blossom	buttercup|dandelion|flower|plant
1f337	tulip	blossom|flower|growth|plant
1fabb	hyacinth	bloom|bluebonnet|flower|indigo|lavender|lilac|lupine|plant|purple|shrub|snapdragon|spring|violet
1f331	seedling	plant|sapling|sprout|young
1fab4	potted plant	decor|grow|house|nurturing|plant|pot|potted
1f332	evergreen tree	christmas|evergreen|forest|pine|tree
1f333	deciduous tree	deciduous|forest|green|habitat|shedding|tree
1f334	palm tree	beach|palm|plant|tree|tropical
1f335	cactus	desert|drought|nature|plant
1f33e	sheaf of rice	ear|grain|grains|plant|rice|sheaf
1f33f	herb	leaf|plant
2618	shamrock	irish|plant
1f340	four leaf clover	4|clover|four|four-leaf|irish|leaf|lucky|plant
1f341	maple leaf	falling|leaf|maple
1f342	fallen leaf	autumn|fall|fallen|falling|leaf
1f343	leaf fluttering in wind	blow|flutter|fluttering|leaf|wind
1fab9	empty nest	branch|empty|home|nest|nesting
1faba	nest with eggs	bird|branch|egg|eggs|nest|nesting
1f344	mushroom	fungus|toadstool
1fabe	leafless tree	bare|barren|branches|dead|drought|leafless|tree|trunk|winter|wood
1f347	grapes	dionysus|fruit|grape
1f348	melon	cantaloupe|fruit
1f349	watermelon	fruit
1f34a	tangerine	c|citrus|fruit|nectarine|orange|vitamin
1f34b	lemon	citrus|fruit|sour
1f34b 200d 1f7e9	lime	acidity|citrus|cocktail|fruit|garnish|key|margarita|mojito|refreshing|salsa|sour|tangy|tequila|tropical|zest
1f34c	banana	fruit|potassium
1f34d	pineapple	colada|fruit|pina|tropical
1f96d	mango	food|fruit|tropical
1f34e	red apple	apple|diet|food|fruit|health|red|ripe
1f34f	green apple	apple|fruit|green
1f350	pear	fruit
1f351	peach	fruit
1f352	cherries	berries|cherry|fruit|red
1f353	strawberry	berry|fruit
1fad0	blueberries	berries|berry|bilberry|blue|blueberry|food|fruit
1f95d	kiwi fruit	food|fruit|kiwi
1f345	tomato	food|fruit|vegetable
1fad2	olive	food
1f965	coconut	colada|palm|piña
1f951	avocado	food|fruit
1f346	eggplant	aubergine|vegetable
1f954	potato	food|vegetable
1f955	carrot	food|vegetable
1f33d	ear of corn	corn|crops|ear|farm|maize|maze
1f336	hot pepper	hot|pepper
1fad1	bell pepper	bell|capsicum|food|pepper|vegetable
1f952	cucumber	food|pickle|vegetable
1f96c	leafy green	bok|burgers|cabbage|choy|green|kale|leafy|lettuce|salad
1f966	broccoli	cabbage|wild
1f9c4	garlic	flavoring
1f9c5	onion	flavoring
1f95c	peanuts	food|nut|peanut|vegetable
1fad8	beans	food|kidney|legume|small
1f330	chestnut	almond|plant
1fada	ginger root	beer|ginger|health|herb|natural|root|spice
1fadb	pea pod	beans|beanstalk|edamame|legume|pea|pod|soybean|vegetable|veggie
1f344 200d 1f7eb	brown mushroom	food|fungi|fungus|mushroom|nature|pizza|portobello|shiitake|shroom|spore|sprout|toppings|truffle|vegetable|vegetarian|veggie
1fadc	root vegetable	beet|food|garden|radish|root|salad|turnip|vegetable|vegetarian
1f35e	bread	carbs|food|grain|loaf|restaurant|toast|wheat
1f950	croissant	bread|breakfast|crescent|food|french|roll
1f956	baguette bread	baguette|bread|food|french
1fad3	flatbread	arepa|bread|food|gordita|lavash|naan|pita
1f968	pretzel	convoluted|twisted
1f96f	bagel	bakery|bread|breakfast|schmear
1f95e	pancakes	breakfast|crêpe|food|hotcake|pancake
1f9c7	waffle	breakfast|indecisive|iron
1f9c0	cheese wedge	cheese|wedge
1f356	meat on bone	bone|meat
1f357	poultry leg	bone|chicken|drumstick|hungry|leg|poultry|turkey
1f969	cut of meat	chop|cut|lambchop|meat|porkchop|red|steak
1f953	bacon	breakfast|food|meat
1f354	hamburger	burger|eat|fast|food|hungry
1f35f	french fries	fast|food|french|fries
1f355	pizza	cheese|food|hungry|pepperoni|slice
1f32d	hot dog	dog|frankfurter|hot|hotdog|sausage
1f96a	sandwich	bread
1f32e	taco	mexican
1f32f	burrito	mexican|wrap
1fad4	tamale	food|mexican|pamonha|wrapped
1f959	stuffed flatbread	falafel|flatbread|food|gyro|kebab|stuffed
1f9c6	falafel	chickpea|meatball
1f95a	egg	breakfast|food
1f373	cooking	breakfast|easy|egg|fry|frying|over|pan|restaurant|side|sunny|up
1f958	shallow pan of food	casserole|food|paella|pan|shallow
1f372	pot of food	food|pot|soup|stew
1fad5	fondue	cheese|chocolate|food|melted|pot|ski
1f963	bowl with spoon	bowl|breakfast|cereal|congee|oatmeal|porridge|spoon
1f957	green salad	food|green|salad
1f37f	popcorn	corn|movie|pop
1f9c8	butter	dairy
1f9c2	salt	condiment|flavor|mad|salty|shaker|taste|upset
1f96b	canned food	can|canned|food
1f371	bento box	bento|box|food
1f358	rice cracker	cracker|food|rice
1f359	rice ball	ball|food|japanese|rice
1f35a	cooked rice	cooked|food|rice
1f35b	curry rice	curry|food|rice
1f35c	steaming bowl	bowl|chopsticks|food|noodle|pho|ramen|soup|steaming
1f35d	spaghetti	food|meatballs|pasta|restaurant
1f360	roasted sweet potato	food|potato|roasted|sweet
1f362	oden	food|kebab|restaurant|seafood|skewer|stick
1f363	sushi	food
1f364	fried shrimp	fried|prawn|shrimp|tempura
1f365	fish cake with swirl	cake|fish|food|pastry|restaurant|swirl
1f96e	moon cake	autumn|cake|festival|moon|yuèbǐng
1f361	dango	dessert|japanese|skewer|stick|sweet
1f95f	dumpling	empanada|gyōza|jiaozi|pierogi|potsticker
1f960	fortune cookie	cookie|fortune|prophecy
1f961	takeout box	box|chopsticks|delivery|food|oyster|pail|takeout
1f366	soft ice cream	cream|dessert|food|ice|icecream|restaurant|serve|soft|sweet
1f367	shaved ice	dessert|ice|restaurant|shaved|sweet
1f368	ice cream	cream|dessert|food|ice|restaurant|sweet
1f369	doughnut	breakfast|dessert|donut|food|sweet
1f36a	cookie	chip|chocolate|dessert|sweet
1f382	birthday cake	bday|birthday|cake|celebration|dessert|happy|pastry|sweet
1f370	shortcake	cake|dessert|pastry|slice|sweet
1f9c1	cupcake	bakery|dessert|sprinkles|sugar|sweet|treat
1f967	pie	apple|filling|fruit|meat|pastry|pumpkin|slice
1f36b	chocolate bar	bar|candy|chocolate|dessert|halloween|sweet|tooth
1f36c	candy	cavities|dessert|halloween|restaurant|sweet|tooth|wrapper
1f36d	lollipop	candy|dessert|food|restaurant|sweet
1f36e	custard	dessert|pudding|sweet
1f36f	honey pot	barrel|bear|food|honey|honeypot|jar|pot|sweet
1f37c	baby bottle	babies|baby|birth|born|bottle|drink|infant|milk|newborn
1f95b	glass of milk	drink|glass|milk
2615	hot beverage	beverage|cafe|caffeine|chai|coffee|drink|hot|morning|steaming|tea
1fad6	teapot	brew|drink|food|pot|tea
1f375	teacup without handle	beverage|cup|drink|handle|oolong|tea|teacup
1f376	sake	bar|beverage|bottle|cup|drink|restaurant
1f37e	bottle with popping cork	bar|bottle|cork|drink|popping
1f377	wine glass	alcohol|bar|beverage|booze|club|drink|drinking|drinks|glass|restaurant|wine
1f378	cocktail glass	alcohol|bar|booze|club|cocktail|drink|drinking|drinks|glass|mad|martini|men
1f379	tropical drink	alcohol|bar|booze|club|cocktail|drink|drinking|drinks|drunk|mai|party|tai|tropical|tropics
1f37a	beer mug	alcohol|ale|bar|beer|booze|drink|drinking|drinks|mug|octoberfest|oktoberfest|pint|stein|summer
1f37b	clinking beer mugs	alcohol|bar|beer|booze|bottoms|cheers|clink|clinking|drinking|drinks|mugs
1f942	clinking glasses	celebrate|clink|clinking|drink|glass|glasses
1f943	tumbler glass	glass|liquor|scotch|shot|tumbler|whiskey|whisky
1fad7	pouring liquid	accident|drink|empty|glass|liquid|oops|pour|pouring|spill|water
1f964	cup with straw	cup|drink|juice|malt|soda|soft|straw|water
1f9cb	bubble tea	boba|bubble|food|milk|pearl|tea
1f9c3	beverage box	beverage|box|juice|straw|sweet
1f9c9	mate	drink
1f9ca	ice	cold|cube|iceberg
1f962	chopsticks	hashi|jeotgarak|kuaizi
1f37d	fork and knife with plate	cooking|dinner|eat|fork|knife|plate
1f374	fork and knife	breakfast|breaky|cooking|cutlery|delicious|dinner|eat|feed|food|fork|hungry|knife|lunch|restaurant|yum|yummy
1f944	spoon	eat|tableware
1f52a	kitchen knife	chef|cooking|hocho|kitchen|knife|tool|weapon
1fad9	jar	condiment|container|empty|nothing|sauce|store
1f3fa	amphora	aquarius|cooking|drink|jug|tool|weapon|zodiac
1f30d	globe showing Europe-Africa	africa|earth|europe|europe-africa|globe|showing|world
1f30e	globe showing Americas	americas|earth|globe|showing|world
1f30f	globe showing Asia-Australia	asia|asia-australia|australia|earth|globe|showing|world
1f310	globe with meridians	earth|globe|internet|meridians|web|world|worldwide
1f5fa	world map	map|world
1f5fe	map of Japan	japan|map
1f9ed	compass	direction|magnetic|navigation|orienteering
1f3d4	snow-capped mountain	cold|mountain|snow|snow-capped
26f0	mountain	mountain
1f6d8	landslide	avalanche|danger|disaster|earthquake|mountain|mudslide|rocks
1f30b	volcano	eruption|mountain|nature
1f5fb	mount fuji	fuji|mount|mountain|nature
1f3d5	camping	camping
1f3d6	beach with umbrella	beach|umbrella
1f3dc	desert	desert
1f3dd	desert island	desert|island
1f3de	national park	national|park
1f3df	stadium	stadium
1f3db	classical building	building|classical
1f3d7	building construction	building|construction|crane
1f9f1	brick	bricks|clay|mortar|wall
1faa8	rock	boulder|heavy|solid|stone|tough
1fab5	wood	log|lumber|timber
1f6d6	hut	home|house|roundhouse|shelter|yurt
1f3d8	houses	house
1f3da	derelict house	derelict|home|house
1f3e0	house	building|country|heart|home|ranch|settle|simple|suburban|suburbia|where
1f3e1	house with garden	building|country|garden|heart|home|house|ranch|settle|simple|suburban|suburbia|where
1f3e2	office building	building|city|cubical|job|office
1f3e3	Japanese post office	building|japanese|office|post
1f3e4	post office	building|european|office|post
1f3e5	hospital	building|doctor|medicine
1f3e6	bank	building
1f3e8	hotel	building
1f3e9	love hotel	building|hotel|love
1f3ea	convenience store	24|building|convenience|hours|store
1f3eb	school	building
1f3ec	department store	building|department|store
1f3ed	factory	building
1f3ef	Japanese castle	building|castle|japanese
1f3f0	castle	building|european
1f492	wedding	chapel|hitched|nuptials|romance
1f5fc	Tokyo tower	tokyo|tower
1f5fd	Statue of Liberty	liberty|new|ny|nyc|statue|york
26ea	church	bless|chapel|christian|cross|religion
1f54c	mosque	islam|masjid|muslim|religion
1f6d5	hindu temple	hindu|temple
1f54d	synagogue	jew|jewish|judaism|religion|temple
26e9	shinto shrine	religion|shinto|shrine
1f54b	kaaba	hajj|islam|muslim|religion|umrah
26f2	fountain	fountain
26fa	tent	camping
1f301	foggy	fog
1f303	night with stars	night|star|stars
1f3d9	cityscape	city
1f304	sunrise over mountains	morning|mountains|over|sun|sunrise
1f305	sunrise	morning|nature|sun
1f306	cityscape at dusk	at|building|city|cityscape|dusk|evening|landscape|sun|sunset
1f307	sunset	building|dusk|sun
1f309	bridge at night	at|bridge|night
2668	hot springs	hot|hotsprings|springs|steaming
1f3a0	carousel horse	carousel|entertainment|horse
1f6dd	playground slide	amusement|park|play|playground|playing|slide|sliding|theme
1f3a1	ferris wheel	amusement|ferris|park|theme|wheel
1f3a2	roller coaster	amusement|coaster|park|roller|theme
1f488	barber pole	barber|cut|fresh|haircut|pole|shave
1f3aa	circus tent	circus|tent
1f682	locomotive	caboose|engine|railway|steam|train|trains|travel
1f683	railway car	car|electric|railway|train|tram|travel|trolleybus
1f684	high-speed train	high-speed|railway|shinkansen|speed|train
1f685	bullet train	bullet|high-speed|nose|railway|shinkansen|speed|train|travel
1f686	train	arrived|choo|railway
1f687	metro	subway|travel
1f688	light rail	arrived|light|monorail|rail|railway
1f689	station	railway|train
1f68a	tram	trolleybus
1f69d	monorail	vehicle
1f69e	mountain railway	car|mountain|railway|trip
1f68b	tram car	bus|car|tram|trolley|trolleybus
1f68c	bus	school|vehicle
1f68d	oncoming bus	bus|cars|oncoming
1f68e	trolleybus	bus|tram|trolley
1f690	minibus	bus|drive|van|vehicle
1f691	ambulance	emergency|vehicle
1f692	fire engine	engine|fire|truck
1f693	police car	5–0|car|cops|patrol|police
1f694	oncoming police car	car|oncoming|police
1f695	taxi	cab|cabbie|car|drive|vehicle|yellow
1f696	oncoming taxi	cab|cabbie|cars|drove|hail|oncoming|taxi|yellow
1f697	automobile	car|driving|vehicle
1f698	oncoming automobile	automobile|car|cars|drove|oncoming|vehicle
1f699	sport utility vehicle	car|drive|recreational|sport|sportutility|utility|vehicle
1f6fb	pickup truck	automobile|car|flatbed|pick-up|pickup|transportation|truck
1f69a	delivery truck	car|delivery|drive|truck|vehicle
1f69b	articulated lorry	articulated|car|drive|lorry|move|semi|truck|vehicle
1f69c	tractor	vehicle
1f3ce	racing car	car|racing|zoom
1f3cd	motorcycle	racing
1f6f5	motor scooter	motor|scooter
1f9bd	manual wheelchair	accessibility|manual|wheelchair
1f9bc	motorized wheelchair	accessibility|motorized|wheelchair
1f6fa	auto rickshaw	auto|rickshaw|tuk
1f6b2	bicycle	bike|class|cycle|cycling|cyclist|gang|ride|spin|spinning
1f6f4	kick scooter	kick|scooter
1f6f9	skateboard	board|skate|skater|wheels
1f6fc	roller skate	blades|roller|skate|skates|sport
1f68f	bus stop	bus|busstop|stop
1f6e3	motorway	highway|road
1f6e4	railway track	railway|track|train
1f6e2	oil drum	drum|oil
26fd	fuel pump	diesel|fuel|fuelpump|gas|gasoline|pump|station
1f6de	wheel	car|circle|tire|turn|vehicle
1f6a8	police car light	alarm|alert|beacon|car|emergency|light|police|revolving|siren
1f6a5	horizontal traffic light	horizontal|intersection|light|signal|stop|stoplight|traffic
1f6a6	vertical traffic light	drove|intersection|light|signal|stop|stoplight|traffic|vertical
1f6d1	stop sign	octagonal|sign|stop
1f6a7	construction	barrier
2693	anchor	ship|tool
1f6df	ring buoy	buoy|float|life|lifesaver|preserver|rescue|ring|safety|save|saver|swim
26f5	sailboat	boat|resort|sailing|sea|yacht
1f6f6	canoe	boat
1f6a4	speedboat	billionaire|boat|lake|luxury|millionaire|summer|travel
1f6f3	passenger ship	passenger|ship
26f4	ferry	boat|passenger
1f6e5	motor boat	boat|motor|motorboat
1f6a2	ship	boat|passenger|travel
2708	airplane	aeroplane|fly|flying|jet|plane|travel
1f6e9	small airplane	aeroplane|airplane|plane|small
1f6eb	airplane departure	aeroplane|airplane|check-in|departure|departures|plane
1f6ec	airplane arrival	aeroplane|airplane|arrival|arrivals|arriving|landing|plane
1fa82	parachute	hang-glide|parasail|skydive
1f4ba	seat	chair
1f681	helicopter	copter|roflcopter|travel|vehicle
1f69f	suspension railway	railway|suspension
1f6a0	mountain cableway	cable|cableway|gondola|lift|mountain|ski
1f6a1	aerial tramway	aerial|cable|car|gondola|ropeway|tramway
1f6f0	satellite	space
1f680	rocket	launch|rockets|space|travel
1f6f8	flying saucer	aliens|extra|flying|saucer|terrestrial|ufo
1f6ce	bellhop bell	bell|bellhop|hotel
1f9f3	luggage	bag|packing|roller|suitcase|travel
231b	hourglass done	done|hourglass|sand|time|timer
23f3	hourglass not done	done|flowing|hourglass|hours|not|sand|timer|waiting|yolo
231a	watch	clock|time
23f0	alarm clock	alarm|clock|hours|hrs|late|time|waiting
23f1	stopwatch	clock|time
23f2	timer clock	clock|timer
1f570	mantelpiece clock	clock|mantelpiece|time
1f55b	twelve o’clock	12|12:00|clock|o’clock|time|twelve
1f567	twelve-thirty	12|12:30|30|clock|thirty|time|twelve
1f550	one o’clock	1|1:00|clock|one|o’clock|time
1f55c	one-thirty	1|1:30|30|clock|one|thirty|time
1f551	two o’clock	2|2:00|clock|o’clock|time|two
1f55d	two-thirty	2|2:30|30|clock|thirty|time|two
1f552	three o’clock	3|3:00|clock|o’clock|three|time
1f55e	three-thirty	3|30|3:30|clock|thirty|three|time
1f553	four o’clock	4|4:00|clock|four|o’clock|time
1f55f	four-thirty	30|4|4:30|clock|four|thirty|time
1f554	five o’clock	5|5:00|clock|five|o’clock|time
1f560	five-thirty	30|5|5:30|clock|five|thirty|time
1f555	six o’clock	6|6:00|clock|o’clock|six|time
1f561	six-thirty	30|6|6:30|clock|six|thirty
1f556	seven o’clock	0|7|7:00|clock|o’clock|seven
1f562	seven-thirty	30|7|7:30|clock|seven|thirty
1f557	eight o’clock	8|8:00|clock|eight|o’clock|time
1f563	eight-thirty	30|8|8:30|clock|eight|thirty|time
1f558	nine o’clock	9|9:00|clock|nine|o’clock|time
1f564	nine-thirty	30|9|9:30|clock|nine|thirty|time
1f559	ten o’clock	0|10|10:00|clock|o’clock|ten
1f565	ten-thirty	10|10:30|30|clock|ten|thirty|time
1f55a	eleven o’clock	11|11:00|clock|eleven|o’clock|time
1f566	eleven-thirty	11|11:30|30|clock|eleven|thirty|time
1f311	new moon	dark|moon|new|space
1f312	waxing crescent moon	crescent|dreams|moon|space|waxing
1f313	first quarter moon	first|moon|quarter|space
1f314	waxing gibbous moon	gibbous|moon|space|waxing
1f315	full moon	full|moon|space
1f316	waning gibbous moon	gibbous|moon|space|waning
1f317	last quarter moon	last|moon|quarter|space
1f318	waning crescent moon	crescent|moon|space|waning
1f319	crescent moon	crescent|moon|ramadan|space
1f31a	new moon face	face|moon|new|space
1f31b	first quarter moon face	face|first|moon|quarter|space
1f31c	last quarter moon face	dreams|face|last|moon|quarter
1f321	thermometer	weather
2600	sun	bright|rays|space|sunny|weather
1f31d	full moon face	bright|face|full|moon
1f31e	sun with face	beach|bright|day|face|heat|shine|sun|sunny|sunshine|weather
1fa90	ringed planet	planet|ringed|saturn|saturnine
2b50	star	astronomy|medium|stars|white
1f31f	glowing star	glittery|glow|glowing|night|shining|sparkle|star|win
1f320	shooting star	falling|night|shooting|space|star
1f30c	milky way	milky|space|way
2601	cloud	weather
26c5	sun behind cloud	behind|cloud|cloudy|sun|weather
26c8	cloud with lightning and rain	cloud|lightning|rain|thunder|thunderstorm
1f324	sun behind small cloud	behind|cloud|sun|weather
1f325	sun behind large cloud	behind|cloud|sun|weather
1f326	sun behind rain cloud	behind|cloud|rain|sun|weather
1f327	cloud with rain	cloud|rain|weather
1f328	cloud with snow	cloud|cold|snow|weather
1f329	cloud with lightning	cloud|lightning|weather
1f32a	tornado	cloud|weather|whirlwind
1f32b	fog	cloud|weather
1f32c	wind face	blow|cloud|face|wind
1f300	cyclone	dizzy|hurricane|twister|typhoon|weather
1f308	rainbow	gay|genderqueer|glbt|glbtq|lesbian|lgbt|lgbtq|lgbtqia|nature|pride|queer|rain|trans|transgender|weather
1f302	closed umbrella	closed|clothing|rain|umbrella
2602	umbrella	clothing|rain
2614	umbrella with rain drops	clothing|drop|drops|rain|umbrella|weather
26f1	umbrella on ground	ground|rain|sun|umbrella
26a1	high voltage	danger|electric|electricity|high|lightning|nature|thunder|thunderbolt|voltage|zap
2744	snowflake	cold|snow|weather
2603	snowman	cold|man|snow
26c4	snowman without snow	cold|man|snow|snowman
2604	comet	space
1f525	fire	af|burn|flame|hot|lit|litaf|tool
1f4a7	droplet	cold|comic|drop|nature|sad|sweat|tear|water|weather
1f30a	water wave	nature|ocean|surf|surfer|surfing|water|wave
1f383	jack-o-lantern	celebration|halloween|jack|lantern|pumpkin
1f384	Christmas tree	celebration|christmas|tree
1f386	fireworks	boom|celebration|entertainment|yolo
1f387	sparkler	boom|celebration|fireworks|sparkle
1f9e8	firecracker	dynamite|explosive|fire|fireworks|light|pop|popping|spark
2728	sparkles	*|magic|sparkle|star
1f388	balloon	birthday|celebrate|celebration
1f389	party popper	awesome|birthday|celebrate|celebration|excited|hooray|party|popper|tada|woohoo
1f38a	confetti ball	ball|celebrate|celebration|confetti|party|woohoo
1f38b	tanabata tree	banner|celebration|japanese|tanabata|tree
1f38d	pine decoration	bamboo|celebration|decoration|japanese|pine|plant
1f38e	Japanese dolls	celebration|doll|dolls|festival|japanese
1f38f	carp streamer	carp|celebration|streamer
1f390	wind chime	bell|celebration|chime|wind
1f391	moon viewing ceremony	celebration|ceremony|moon|viewing
1f9e7	red envelope	envelope|gift|good|hóngbāo|lai|luck|money|red|see
1f380	ribbon	celebration
1f381	wrapped gift	birthday|bow|box|celebration|christmas|gift|present|surprise|wrapped
1f397	reminder ribbon	celebration|reminder|ribbon
1f39f	admission tickets	admission|ticket|tickets
1f3ab	ticket	admission|stub
1f396	military medal	award|celebration|medal|military
1f3c6	trophy	champion|champs|prize|slay|sport|victory|win|winning
1f3c5	sports medal	award|gold|medal|sports|winner
1f947	1st place medal	1st|first|gold|medal|place
1f948	2nd place medal	2nd|medal|place|second|silver
1f949	3rd place medal	3rd|bronze|medal|place|third
26bd	soccer ball	ball|football|futbol|soccer|sport
26be	baseball	ball|sport
1f94e	softball	ball|glove|sports|underarm
1f3c0	basketball	ball|hoop|sport
1f3d0	volleyball	ball|game
1f3c8	american football	american|ball|bowl|football|sport|super
1f3c9	rugby football	ball|football|rugby|sport
1f3be	tennis	ball|racquet|sport
1f94f	flying disc	disc|flying|ultimate
1f3b3	bowling	ball|game|sport|strike
1f3cf	cricket game	ball|bat|cricket|game
1f3d1	field hockey	ball|field|game|hockey|stick
1f3d2	ice hockey	game|hockey|ice|puck|stick
1f94d	lacrosse	ball|goal|sports|stick
1f3d3	ping pong	ball|bat|game|paddle|ping|pingpong|pong|table|tennis
1f3f8	badminton	birdie|game|racquet|shuttlecock
1f94a	boxing glove	boxing|glove
1f94b	martial arts uniform	arts|judo|karate|martial|taekwondo|uniform
1f945	goal net	goal|net
26f3	flag in hole	flag|golf|hole|sport
26f8	ice skate	ice|skate|skating
1f3a3	fishing pole	entertainment|fish|fishing|pole|sport
1f93f	diving mask	diving|mask|scuba|snorkeling
1f3bd	running shirt	athletics|running|sash|shirt
1f3bf	skis	ski|snow|sport
1f6f7	sled	luge|sledge|sleigh|snow|toboggan
1f94c	curling stone	curling|game|rock|stone
1f3af	bullseye	bull|dart|direct|entertainment|game|hit|target
1fa80	yo-yo	fluctuate|toy
1fa81	kite	fly|soar
1f52b	water pistol	gun|handgun|pistol|revolver|tool|water|weapon
1f3b1	pool 8 ball	8|8ball|ball|billiard|eight|game|pool
1f52e	crystal ball	ball|crystal|fairy|fairytale|fantasy|fortune|future|magic|tale|tool
1fa84	magic wand	magic|magician|wand|witch|wizard
1f3ae	video game	controller|entertainment|game|video
1f579	joystick	game|video|videogame
1f3b0	slot machine	casino|gamble|gambling|game|machine|slot|slots
1f3b2	game die	dice|die|entertainment|game
1f9e9	puzzle piece	clue|interlocking|jigsaw|piece|puzzle
1f9f8	teddy bear	bear|plaything|plush|stuffed|teddy|toy
1fa85	piñata	candy|celebrate|celebration|cinco|de|festive|mayo|party|pinada|pinata
1faa9	mirror ball	ball|dance|disco|glitter|mirror|party
1fa86	nesting dolls	babooshka|baboushka|babushka|doll|dolls|matryoshka|nesting|russia
2660	spade suit	card|game|spade|suit
2665	heart suit	card|emotion|game|heart|hearts|suit
2666	diamond suit	card|diamond|game|suit
2663	club suit	card|club|clubs|game|suit
265f	chess pawn	chess|dupe|expendable|pawn
1f0cf	joker	card|game|wildcard
1f004	mahjong red dragon	dragon|game|mahjong|red
1f3b4	flower playing cards	card|cards|flower|game|japanese|playing
1f3ad	performing arts	actor|actress|art|arts|entertainment|mask|performing|theater|theatre|thespian
1f5bc	framed picture	art|frame|framed|museum|painting|picture
1f3a8	artist palette	art|artist|artsy|arty|colorful|creative|entertainment|museum|painter|painting|palette
1f9f5	thread	needle|sewing|spool|string
1faa1	sewing needle	embroidery|needle|sew|sewing|stitches|sutures|tailoring|thread
1f9f6	yarn	ball|crochet|knit
1faa2	knot	cord|rope|tangled|tie|twine|twist
1f453	glasses	clothing|eye|eyeglasses|eyewear
1f576	sunglasses	dark|eye|eyewear|glasses
1f97d	goggles	dive|eye|protection|scuba|swimming|welding
1f97c	lab coat	clothes|coat|doctor|dr|experiment|jacket|lab|scientist|white
1f9ba	safety vest	emergency|safety|vest
1f454	necktie	clothing|employed|serious|shirt|tie
1f455	t-shirt	blue|casual|clothes|clothing|collar|dressed|shirt|shopping|tshirt|weekend
1f456	jeans	blue|casual|clothes|clothing|denim|dressed|pants|shopping|trousers|weekend
1f9e3	scarf	bundle|cold|neck|up
1f9e4	gloves	hand
1f9e5	coat	brr|bundle|cold|jacket|up
1f9e6	socks	stocking
1f457	dress	clothes|clothing|dressed|fancy|shopping
1f458	kimono	clothing|comfortable
1f97b	sari	clothing|dress
1fa71	one-piece swimsuit	bathing|one-piece|suit|swimsuit
1fa72	briefs	bathing|one-piece|suit|swimsuit|underwear
1fa73	shorts	bathing|pants|suit|swimsuit|underwear
1f459	bikini	bathing|beach|clothing|pool|suit|swim
1f45a	woman’s clothes	blouse|clothes|clothing|collar|dress|dressed|lady|shirt|shopping|woman|woman’s
1faad	folding hand fan	clack|clap|cool|cooling|dance|fan|flirt|flutter|folding|hand|hot|shy
1f45b	purse	clothes|clothing|coin|dress|fancy|handbag|shopping
1f45c	handbag	bag|clothes|clothing|dress|lady|purse|shopping
1f45d	clutch bag	bag|clothes|clothing|clutch|dress|handbag|pouch|purse
1f6cd	shopping bags	bag|bags|hotel|shopping
1f392	backpack	backpacking|bag|bookbag|education|rucksack|satchel|school
1fa74	thong sandal	beach|flip|flop|sandal|sandals|shoe|thong|thongs|zōri
1f45e	man’s shoe	brown|clothes|clothing|feet|foot|kick|man|man’s|shoe|shoes|shopping
1f45f	running shoe	athletic|clothes|clothing|fast|kick|running|shoe|shoes|shopping|sneaker|tennis
1f97e	hiking boot	backpacking|boot|brown|camping|hiking|outdoors|shoe
1f97f	flat shoe	ballet|comfy|flat|flats|shoe|slip-on|slipper
1f460	high-heeled shoe	clothes|clothing|dress|fashion|heel|heels|high-heeled|shoe|shoes|shopping|stiletto|woman
1f461	woman’s sandal	clothing|sandal|shoe|woman|woman’s
1fa70	ballet shoes	ballet|dance|shoes
1f462	woman’s boot	boot|clothes|clothing|dress|shoe|shoes|shopping|woman|woman’s
1faae	hair pick	afro|comb|groom|hair|pick
1f451	crown	clothing|family|king|medieval|queen|royal|royalty|win
1f452	woman’s hat	clothes|clothing|garden|hat|hats|party|woman|woman’s
1f3a9	top hat	clothes|clothing|fancy|formal|hat|magic|top|tophat
1f393	graduation cap	cap|celebration|clothing|education|graduation|hat|scholar
1f9e2	billed cap	baseball|bent|billed|cap|dad|hat
1fa96	military helmet	army|helmet|military|soldier|war|warrior
26d1	rescue worker’s helmet	aid|cross|face|hat|helmet|rescue|worker’s
1f4ff	prayer beads	beads|clothing|necklace|prayer|religion
1f484	lipstick	cosmetics|date|makeup
1f48d	ring	diamond|engaged|engagement|married|romance|shiny|sparkling|wedding
1f48e	gem stone	diamond|engagement|gem|jewel|money|romance|stone|wedding
1f507	muted speaker	mute|muted|quiet|silent|sound|speaker
1f508	speaker low volume	low|soft|sound|speaker|volume
1f509	speaker medium volume	medium|sound|speaker|volume
1f50a	speaker high volume	high|loud|music|sound|speaker|volume
1f4e2	loudspeaker	address|communication|loud|public|sound
1f4e3	megaphone	cheering|sound
1f4ef	postal horn	horn|post|postal
1f514	bell	break|church|sound
1f515	bell with slash	bell|forbidden|mute|no|not|prohibited|quiet|silent|slash|sound
1f3bc	musical score	music|musical|note|score
1f3b5	musical note	music|musical|note|sound
1f3b6	musical notes	music|musical|note|notes|sound
1f399	studio microphone	mic|microphone|music|studio
1f39a	level slider	level|music|slider
1f39b	control knobs	control|knobs|music
1f3a4	microphone	karaoke|mic|music|sing|sound
1f3a7	headphone	earbud|sound
1f4fb	radio	entertainment|tbt|video
1f3b7	saxophone	instrument|music|sax
1f3ba	trumpet	instrument|music
1fa8a	trombone	brass|instrument|jazz|music|sad|slide
1fa97	accordion	box|concertina|instrument|music|squeeze|squeezebox
1f3b8	guitar	instrument|music|strat
1f3b9	musical keyboard	instrument|keyboard|music|musical|piano
1f3bb	violin	instrument|music
1fa95	banjo	music|stringed
1f941	drum	drumsticks|music
1fa98	long drum	beat|conga|drum|instrument|long|rhythm
1fa87	maracas	cha|dance|instrument|music|party|percussion|rattle|shake|shaker
1fa88	flute	band|fife|flautist|instrument|marching|music|orchestra|piccolo|pipe|recorder|woodwind
1fa89	harp	cupid|instrument|love|music|orchestra
1f4f1	mobile phone	cell|communication|mobile|phone|telephone
1f4f2	mobile phone with arrow	arrow|build|call|cell|communication|mobile|phone|receive|telephone
260e	telephone	phone
1f4de	telephone receiver	communication|phone|receiver|telephone|voip
1f4df	pager	communication
1f4e0	fax machine	communication|fax|machine
1f50b	battery	battery
1faab	low battery	battery|drained|electronic|energy|low|power
1f50c	electric plug	electric|electricity|plug
1f4bb	laptop	computer|office|pc|personal
1f5a5	desktop computer	computer|desktop|monitor
1f5a8	printer	computer
2328	keyboard	computer
1f5b1	computer mouse	computer|mouse
1f5b2	trackball	computer
1f4bd	computer disk	computer|disk|minidisk|optical
1f4be	floppy disk	computer|disk|floppy
1f4bf	optical disk	blu-ray|cd|computer|disk|dvd|optical
1f4c0	dvd	blu-ray|cd|computer|disk|optical
1f9ee	abacus	calculation|calculator
1f3a5	movie camera	bollywood|camera|cinema|film|hollywood|movie|record
1f39e	film frames	cinema|film|frames|movie
1f4fd	film projector	cinema|film|movie|projector|video
1f3ac	clapper board	action|board|clapper|movie
1f4fa	television	tv|video
1f4f7	camera	photo|selfie|snap|tbt|trip|video
1f4f8	camera with flash	camera|flash|video
1f4f9	video camera	camcorder|camera|tbt|video
1f4fc	videocassette	old|school|tape|vcr|vhs|video
1f50d	magnifying glass tilted left	glass|lab|left|left-pointing|magnifying|science|search|tilted|tool
1f50e	magnifying glass tilted right	contact|glass|lab|magnifying|right|right-pointing|science|search|tilted|tool
1f56f	candle	light
1f4a1	light bulb	bulb|comic|electric|idea|light
1f526	flashlight	electric|light|tool|torch
1f3ee	red paper lantern	bar|lantern|light|paper|red|restaurant
1fa94	diya lamp	diya|lamp|light|oil
1f4d4	notebook with decorative cover	book|cover|decorated|decorative|education|notebook|school|writing
1f4d5	closed book	book|closed|education
1f4d6	open book	book|education|fantasy|knowledge|library|novels|open|reading
1f4d7	green book	book|education|fantasy|green|library|reading
1f4d8	blue book	blue|book|education|fantasy|library|reading
1f4d9	orange book	book|education|fantasy|library|orange|reading
1f4da	books	book|education|fantasy|knowledge|library|novels|reading|school|study
1f4d3	notebook	notebook
1f4d2	ledger	notebook
1f4c3	page with curl	curl|document|page|paper
1f4dc	scroll	paper
1f4c4	page facing up	document|facing|page|paper|up
1f4f0	newspaper	communication|news|paper
1f5de	rolled-up newspaper	news|newspaper|paper|rolled|rolled-up
1f4d1	bookmark tabs	bookmark|mark|marker|tabs
1f516	bookmark	mark
1f3f7	label	tag
1fa99	coin	dollar|euro|gold|metal|money|rich|silver|treasure
1f4b0	money bag	bag|bank|bet|billion|cash|cost|dollar|gold|million|money|moneybag|paid|paying|pot|rich|win
1fa8e	treasure chest	gem|gold|jewels|loot|money|prize|silver|valuables|wealth
1f4b4	yen banknote	bank|banknote|bill|currency|money|note|yen
1f4b5	dollar banknote	bank|banknote|bill|currency|dollar|money|note
1f4b6	euro banknote	100|bank|banknote|bill|currency|euro|money|note|rich
1f4b7	pound banknote	bank|banknote|bill|billion|cash|currency|money|note|pound|pounds
1f4b8	money with wings	bank|banknote|bill|billion|cash|dollar|fly|million|money|note|pay|wings
1f4b3	credit card	bank|card|cash|charge|credit|money|pay
1f9fe	receipt	accounting|bookkeeping|evidence|invoice|proof
1f4b9	chart increasing with yen	bank|chart|currency|graph|growth|increasing|market|money|rise|trend|upward|yen
2709	envelope	e-mail|email|letter
1f4e7	e-mail	email|letter|mail
1f4e8	incoming envelope	delivering|e-mail|email|envelope|incoming|letter|mail|receive|sent
1f4e9	envelope with arrow	arrow|communication|down|e-mail|email|envelope|letter|mail|outgoing|send|sent
1f4e4	outbox tray	box|email|letter|mail|outbox|sent|tray
1f4e5	inbox tray	box|email|inbox|letter|mail|receive|tray|zero
1f4e6	package	box|communication|delivery|parcel|shipping
1f4eb	closed mailbox with raised flag	closed|communication|flag|mail|mailbox|postbox|raised
1f4ea	closed mailbox with lowered flag	closed|flag|lowered|mail|mailbox|postbox
1f4ec	open mailbox with raised flag	flag|mail|mailbox|open|postbox|raised
1f4ed	open mailbox with lowered flag	flag|lowered|mail|mailbox|open|postbox
1f4ee	postbox	mail|mailbox
1f5f3	ballot box with ballot	ballot|box
270f	pencil	pencil
2712	black nib	black|nib|pen
1f58b	fountain pen	fountain|pen
1f58a	pen	ballpoint
1f58c	paintbrush	painting
1f58d	crayon	crayon
1f4dd	memo	communication|media|notes|pencil
1f4bc	briefcase	office
1f4c1	file folder	file|folder
1f4c2	open file folder	file|folder|open
1f5c2	card index dividers	card|dividers|index
1f4c5	calendar	date
1f4c6	tear-off calendar	calendar|tear-off
1f5d2	spiral notepad	note|notepad|pad|spiral
1f5d3	spiral calendar	calendar|pad|spiral
1f4c7	card index	card|index|old|rolodex|school
1f4c8	chart increasing	chart|data|graph|growth|increasing|right|trend|up|upward
1f4c9	chart decreasing	chart|data|decreasing|down|downward|graph|negative|trend
1f4ca	bar chart	bar|chart|data|graph
1f4cb	clipboard	do|list|notes
1f4cc	pushpin	collage|pin
1f4cd	round pushpin	location|map|pin|pushpin|round
1f4ce	paperclip	paperclip
1f587	linked paperclips	link|linked|paperclip|paperclips
1f4cf	straight ruler	angle|edge|math|ruler|straight|straightedge
1f4d0	triangular ruler	angle|math|rule|ruler|set|slide|triangle|triangular
2702	scissors	cut|cutting|paper|tool
1f5c3	card file box	box|card|file
1f5c4	file cabinet	cabinet|file|filing|paper
1f5d1	wastebasket	can|garbage|trash|waste
1f512	locked	closed|lock|private
1f513	unlocked	cracked|lock|open|unlock
1f50f	locked with pen	ink|lock|locked|nib|pen|privacy
1f510	locked with key	bike|closed|key|lock|locked|secure
1f511	key	keys|lock|major|password|unlock
1f5dd	old key	clue|key|lock|old
1f528	hammer	home|improvement|repairs|tool
1fa93	axe	ax|chop|hatchet|split|wood
26cf	pick	hammer|mining|tool
2692	hammer and pick	hammer|pick|tool
1f6e0	hammer and wrench	hammer|spanner|tool|wrench
1f5e1	dagger	knife|weapon
2694	crossed swords	crossed|swords|weapon
1f4a3	bomb	boom|comic|dangerous|explosion|hot
1fa83	boomerang	rebound|repercussion|weapon
1f3f9	bow and arrow	archer|archery|arrow|bow|sagittarius|tool|weapon|zodiac
1f6e1	shield	weapon
1fa9a	carpentry saw	carpenter|carpentry|cut|lumber|saw|tool|trim
1f527	wrench	home|improvement|spanner|tool
1fa9b	screwdriver	flathead|handy|screw|tool
1f529	nut and bolt	bolt|home|improvement|nut|tool
2699	gear	cog|cogwheel|tool
1f5dc	clamp	compress|tool|vice
2696	balance scale	balance|justice|libra|scale|scales|tool|weight|zodiac
1f9af	white cane	accessibility|blind|cane|probing|white
1f517	link	links
26d3 fe0f 200d 1f4a5	broken chain	break|breaking|broken|chain|cuffs|freedom
26d3	chains	chain
1fa9d	hook	catch|crook|curve|ensnare|point|selling
1f9f0	toolbox	box|chest|mechanic|red|tool
1f9f2	magnet	attraction|horseshoe|magnetic|negative|positive|shape|u
1fa9c	ladder	climb|rung|step
1fa8f	shovel	bury|dig|garden|hole|plant|scoop|snow|spade
2697	alembic	chemistry|tool
1f9ea	test tube	chemist|chemistry|experiment|lab|science|test|tube
1f9eb	petri dish	bacteria|biologist|biology|culture|dish|lab|petri
1f9ec	dna	biologist|evolution|gene|genetics|life
1f52c	microscope	experiment|lab|science|tool
1f52d	telescope	contact|extraterrestrial|science|tool
1f4e1	satellite antenna	aliens|antenna|contact|dish|satellite|science
1f489	syringe	doctor|flu|medicine|needle|shot|sick|tool|vaccination
1fa78	drop of blood	bleed|blood|donation|drop|injury|medicine|menstruation
1f48a	pill	doctor|drugs|medicated|medicine|pills|sick|vitamin
1fa79	adhesive bandage	adhesive|bandage
1fa7c	crutch	aid|cane|disability|help|hurt|injured|mobility|stick
1fa7a	stethoscope	doctor|heart|medicine
1fa7b	x-ray	bones|doctor|medical|skeleton|skull|xray
1f6aa	door	back|closet|front
1f6d7	elevator	accessibility|hoist|lift
1fa9e	mirror	makeup|reflection|reflector|speculum
1fa9f	window	air|frame|fresh|opening|transparent|view
1f6cf	bed	hotel|sleep
1f6cb	couch and lamp	couch|hotel|lamp
1fa91	chair	seat|sit
1f6bd	toilet	bathroom
1faa0	plunger	cup|force|plumber|poop|suction|toilet
1f6bf	shower	water
1f6c1	bathtub	bath
1faa4	mouse trap	bait|cheese|lure|mouse|mousetrap|snare|trap
1fa92	razor	sharp|shave
1f9f4	lotion bottle	bottle|lotion|moisturizer|shampoo|sunscreen
1f9f7	safety pin	diaper|pin|punk|rock|safety
1f9f9	broom	cleaning|sweeping|witch
1f9fa	basket	farming|laundry|picnic
1f9fb	roll of paper	paper|roll|toilet|towels
1faa3	bucket	cask|pail|vat
1f9fc	soap	bar|bathing|clean|cleaning|lather|soapdish
1fae7	bubbles	bubble|burp|clean|floating|pearl|soap|underwater
1faa5	toothbrush	bathroom|brush|clean|dental|hygiene|teeth|toiletry
1f9fd	sponge	absorbing|cleaning|porous|soak
1f9ef	fire extinguisher	extinguish|extinguisher|fire|quench
1f6d2	shopping cart	cart|shopping|trolley
1f6ac	cigarette	smoking
26b0	coffin	dead|death|vampire
1faa6	headstone	cemetery|dead|grave|graveyard|memorial|rip|tomb|tombstone
26b1	funeral urn	ashes|death|funeral|urn
1f9ff	nazar amulet	amulet|bead|blue|charm|evil-eye|nazar|talisman
1faac	hamsa	amulet|fatima|fortune|guide|hand|mary|miriam|palm|protect|protection
1f5ff	moai	face|moyai|statue|stoneface|travel
1faa7	placard	card|demonstration|notice|picket|plaque|protest|sign
1faaa	identification card	card|credentials|document|id|identification|license|security
1f3e7	ATM sign	atm|automated|bank|cash|money|sign|teller
1f6ae	litter in bin sign	bin|litter|litterbin|sign
1f6b0	potable water	drinking|potable|water
267f	wheelchair symbol	access|handicap|symbol|wheelchair
1f6b9	men’s room	bathroom|lavatory|man|men’s|restroom|room|toilet|wc
1f6ba	women’s room	bathroom|lavatory|restroom|room|toilet|wc|woman|women’s
1f6bb	restroom	bathroom|lavatory|toilet|wc
1f6bc	baby symbol	baby|changing|symbol
1f6be	water closet	bathroom|closet|lavatory|restroom|toilet|water|wc
1f6c2	passport control	control|passport
1f6c3	customs	packing
1f6c4	baggage claim	arrived|baggage|bags|case|checked|claim|journey|packing|plane|ready|travel|trip
1f6c5	left luggage	baggage|case|left|locker|luggage
26a0	warning	caution
1f6b8	children crossing	child|children|crossing|pedestrian|traffic
26d4	no entry	do|entry|fail|forbidden|no|not|pass|prohibited|traffic
1f6ab	prohibited	entry|forbidden|no|not|smoke
1f6b3	no bicycles	bicycle|bicycles|bike|forbidden|no|not|prohibited
1f6ad	no smoking	forbidden|no|not|prohibited|smoke|smoking
1f6af	no littering	forbidden|litter|littering|no|not|prohibited
1f6b1	non-potable water	dry|non-drinking|non-potable|prohibited|water
1f6b7	no pedestrians	forbidden|no|not|pedestrian|pedestrians|prohibited
1f4f5	no mobile phones	cell|forbidden|mobile|no|not|phone|phones|prohibited|telephone
1f51e	no one under eighteen	18|age|eighteen|forbidden|no|not|one|prohibited|restriction|underage
2622	radioactive	sign
2623	biohazard	sign
2b06	up arrow	arrow|cardinal|direction|north|up
2197	up-right arrow	arrow|direction|intercardinal|northeast|up-right
27a1	right arrow	arrow|cardinal|direction|east|right
2198	down-right arrow	arrow|direction|down-right|intercardinal|southeast
2b07	down arrow	arrow|cardinal|direction|down|south
2199	down-left arrow	arrow|direction|down-left|intercardinal|southwest
2b05	left arrow	arrow|cardinal|direction|left|west
2196	up-left arrow	arrow|direction|intercardinal|northwest|up-left
2195	up-down arrow	arrow|up-down
2194	left-right arrow	arrow|left-right
21a9	right arrow curving left	arrow|curving|left|right
21aa	left arrow curving right	arrow|curving|left|right
2934	right arrow curving up	arrow|curving|right|up
2935	right arrow curving down	arrow|curving|down|right
1f503	clockwise vertical arrows	arrow|arrows|clockwise|refresh|reload|vertical
1f504	counterclockwise arrows button	again|anticlockwise|arrow|arrows|button|counterclockwise|deja|refresh|rewindershins|vu
1f519	BACK arrow	arrow|back
1f51a	END arrow	arrow|end
1f51b	ON! arrow	arrow|mark|on!
1f51c	SOON arrow	arrow|brb|omw|soon
1f51d	TOP arrow	arrow|homie|top|up
1f6d0	place of worship	place|pray|religion|worship
269b	atom symbol	atheist|atom|symbol
1f549	om	hindu|religion
2721	star of David	david|jew|jewish|judaism|religion|star
2638	wheel of dharma	buddhist|dharma|religion|wheel
262f	yin yang	difficult|lives|religion|tao|taoist|total|yang|yin|yinyang
271d	latin cross	christ|christian|cross|latin|religion
2626	orthodox cross	christian|cross|orthodox|religion
262a	star and crescent	crescent|islam|muslim|ramadan|religion|star
262e	peace symbol	healing|peace|peaceful|symbol
1f54e	menorah	candelabrum|candlestick|hanukkah|jewish|judaism|religion
1f52f	dotted six-pointed star	dotted|fortune|jewish|judaism|six-pointed|star
1faaf	khanda	deg|fateh|khalsa|religion|sikh|sikhism|tegh
2648	Aries	aries|horoscope|ram|zodiac
2649	Taurus	bull|horoscope|ox|taurus|zodiac
264a	Gemini	gemini|horoscope|twins|zodiac
264b	Cancer	cancer|crab|horoscope|zodiac
264c	Leo	horoscope|leo|lion|zodiac
264d	Virgo	horoscope|virgo|zodiac
264e	Libra	balance|horoscope|justice|libra|scales|zodiac
264f	Scorpio	horoscope|scorpio|scorpion|scorpius|zodiac
2650	Sagittarius	archer|horoscope|sagittarius|zodiac
2651	Capricorn	capricorn|goat|horoscope|zodiac
2652	Aquarius	aquarius|bearer|horoscope|water|zodiac
2653	Pisces	fish|horoscope|pisces|zodiac
26ce	Ophiuchus	bearer|ophiuchus|serpent|snake|zodiac
1f500	shuffle tracks button	arrow|button|crossed|shuffle|tracks
1f501	repeat button	arrow|button|clockwise|repeat
1f502	repeat single button	arrow|button|clockwise|once|repeat|single
25b6	play button	arrow|button|play|right|triangle
23e9	fast-forward button	arrow|button|double|fast|fast-forward|forward
23ed	next track button	arrow|button|next|scene|track|triangle
23ef	play or pause button	arrow|button|pause|play|right|triangle
25c0	reverse button	arrow|button|left|reverse|triangle
23ea	fast reverse button	arrow|button|double|fast|reverse|rewind
23ee	last track button	arrow|button|last|previous|scene|track|triangle
1f53c	upwards button	arrow|button|red|up|upwards
23eb	fast up button	arrow|button|double|fast|up
1f53d	downwards button	arrow|button|down|downwards|red
23ec	fast down button	arrow|button|double|down|fast
23f8	pause button	bar|button|double|pause|vertical
23f9	stop button	button|square|stop
23fa	record button	button|circle|record
23cf	eject button	button|eject
1f3a6	cinema	camera|film|movie
1f505	dim button	brightness|button|dim|low
1f506	bright button	bright|brightness|button|light
1f4f6	antenna bars	antenna|bar|bars|cell|communication|mobile|phone|signal|telephone
1f6dc	wireless	broadband|computer|connectivity|hotspot|internet|network|router|smartphone|wi-fi|wifi|wlan
1f4f3	vibration mode	cell|communication|mobile|mode|phone|telephone|vibration
1f4f4	mobile phone off	cell|mobile|off|phone|telephone
2640	female sign	female|sign|woman
2642	male sign	male|man|sign
26a7	transgender symbol	symbol|transgender
2716	multiply	cancel|multiplication|sign|x|×
2795	plus	+
2796	minus	-|heavy|math|sign|−
2797	divide	division|heavy|math|sign|÷
1f7f0	heavy equals sign	answer|equal|equality|equals|heavy|math|sign
267e	infinity	forever|unbounded|universal
203c	double exclamation mark	!|!!|bangbang|double|exclamation|mark|punctuation
2049	exclamation question mark	!|!?|?|exclamation|interrobang|mark|punctuation|question
2753	red question mark	?|mark|punctuation|question|red
2754	white question mark	?|mark|outlined|punctuation|question|white
2755	white exclamation mark	!|exclamation|mark|outlined|punctuation|white
2757	red exclamation mark	!|exclamation|mark|punctuation|red
3030	wavy dash	dash|punctuation|wavy
1f4b1	currency exchange	bank|currency|exchange|money
1f4b2	heavy dollar sign	billion|cash|charge|currency|dollar|heavy|million|money|pay|sign
2695	medical symbol	aesculapius|medical|medicine|staff|symbol
267b	recycling symbol	recycle|recycling|symbol
269c	fleur-de-lis	knights
1f531	trident emblem	anchor|emblem|poseidon|ship|tool|trident
1f4db	name badge	badge|name
1f530	Japanese symbol for beginner	beginner|chevron|green|japanese|leaf|symbol|tool|yellow
2b55	hollow red circle	circle|heavy|hollow|large|o|red
2705	check mark button	button|check|checked|checkmark|complete|completed|done|fixed|mark|tick|✓
2611	check box with check	ballot|box|check|checked|done|off|tick|✓
2714	check mark	check|checked|checkmark|done|heavy|mark|tick|✓
274c	cross mark	cancel|cross|mark|multiplication|multiply|x|×
274e	cross mark button	button|cross|mark|multiplication|multiply|square|x|×
27b0	curly loop	curl|curly|loop
27bf	double curly loop	curl|curly|double|loop
303d	part alternation mark	alternation|mark|part
2733	eight-spoked asterisk	*|asterisk|eight-spoked
2734	eight-pointed star	*|eight-pointed|star
2747	sparkle	*
a9	copyright	c
ae	registered	r
2122	trade mark	mark|tm|trade|trademark
1fadf	splatter	drip|holi|ink|liquid|mess|paint|spill|stain
23 fe0f 20e3	keycap: #	keycap
2a fe0f 20e3	keycap: *	keycap
30 fe0f 20e3	keycap: 0	0|keycap|zero
31 fe0f 20e3	keycap: 1	1|keycap|one
32 fe0f 20e3	keycap: 2	2|keycap|two
33 fe0f 20e3	keycap: 3	3|keycap|three
34 fe0f 20e3	keycap: 4	4|four|keycap
35 fe0f 20e3	keycap: 5	5|five|keycap
36 fe0f 20e3	keycap: 6	6|keycap|six
37 fe0f 20e3	keycap: 7	7|keycap|seven
38 fe0f 20e3	keycap: 8	8|eight|keycap
39 fe0f 20e3	keycap: 9	9|keycap|nine
1f51f	keycap: 10	keycap
1f520	input latin uppercase	abcd|input|latin|letters|uppercase
1f521	input latin lowercase	abcd|input|latin|letters|lowercase
1f522	input numbers	1234|input|numbers
1f523	input symbols	%|&|input|symbols|♪|〒
1f524	input latin letters	abc|alphabet|input|latin|letters
1f170	A button (blood type)	blood|button|type
1f18e	AB button (blood type)	ab|blood|button|type
1f171	B button (blood type)	b|blood|button|type
1f191	CL button	button|cl
1f192	COOL button	button|cool
1f193	FREE button	button|free
2139	information	i
1f194	ID button	button|id|identity
24c2	circled M	circle|circled|m
1f195	NEW button	button|new
1f196	NG button	button|ng
1f17e	O button (blood type)	blood|button|o|type
1f197	OK button	button|ok|okay
1f17f	P button	button|p|parking
1f198	SOS button	button|help|sos
1f199	UP! button	button|mark|up|up!
1f19a	VS button	button|versus|vs
1f201	Japanese “here” button	button|here|japanese|katakana
1f202	Japanese “service charge” button	button|charge|japanese|katakana|service
1f237	Japanese “monthly amount” button	amount|button|ideograph|japanese|monthly
1f236	Japanese “not free of charge” button	button|charge|free|ideograph|japanese|not
1f22f	Japanese “reserved” button	button|ideograph|japanese|reserved
1f250	Japanese “bargain” button	bargain|button|ideograph|japanese
1f239	Japanese “discount” button	button|discount|ideograph|japanese
1f21a	Japanese “free of charge” button	button|charge|free|ideograph|japanese
1f232	Japanese “prohibited” button	button|ideograph|japanese|prohibited
1f251	Japanese “acceptable” button	acceptable|button|ideograph|japanese
1f238	Japanese “application” button	application|button|ideograph|japanese
1f234	Japanese “passing grade” button	button|grade|ideograph|japanese|passing
1f233	Japanese “vacancy” button	button|ideograph|japanese|vacancy
3297	Japanese “congratulations” button	button|congratulations|ideograph|japanese
3299	Japanese “secret” button	button|ideograph|japanese|secret
1f23a	Japanese “open for business” button	business|button|ideograph|japanese|open
1f235	Japanese “no vacancy” button	button|ideograph|japanese|no|vacancy
1f534	red circle	circle|geometric|red
1f7e0	orange circle	circle|orange
1f7e1	yellow circle	circle|yellow
1f7e2	green circle	circle|green
1f535	blue circle	blue|circle|geometric
1f7e3	purple circle	circle|purple
1f7e4	brown circle	brown|circle
26ab	black circle	black|circle|geometric
26aa	white circle	circle|geometric|white
1f7e5	red square	card|penalty|red|square
1f7e7	orange square	orange|square
1f7e8	yellow square	card|penalty|square|yellow
1f7e9	green square	green|square
1f7e6	blue square	blue|square
1f7ea	purple square	purple|square
1f7eb	brown square	brown|square
2b1b	black large square	black|geometric|large|square
2b1c	white large square	geometric|large|square|white
25fc	black medium square	black|geometric|medium|square
25fb	white medium square	geometric|medium|square|white
25fe	black medium-small square	black|geometric|medium-small|square
25fd	white medium-small square	geometric|medium-small|square|white
25aa	black small square	black|geometric|small|square
25ab	white small square	geometric|small|square|white
1f536	large orange diamond	diamond|geometric|large|orange
1f537	large blue diamond	blue|diamond|geometric|large
1f538	small orange diamond	diamond|geometric|orange|small
1f539	small blue diamond	blue|diamond|geometric|small
1f53a	red triangle pointed up	geometric|pointed|red|triangle|up
1f53b	red triangle pointed down	down|geometric|pointed|red|triangle
1f4a0	diamond with a dot	comic|diamond|dot|geometric
1f518	radio button	button|geometric|radio
1f533	white square button	button|geometric|outlined|square|white
1f532	black square button	black|button|geometric|square
1f3c1	chequered flag	checkered|chequered|finish|flag|flags|game|race|racing|sport|win
1f6a9	triangular flag	construction|flag|golf|post|triangular
1f38c	crossed flags	celebration|cross|crossed|flags|japanese
1f3f4	black flag	black|flag|waving
1f3f3	white flag	flag|waving|white
1f3f3 fe0f 200d 1f308	rainbow flag	bisexual|flag|gay|genderqueer|glbt|glbtq|lesbian|lgbt|lgbtq|lgbtqia|pride|queer|rainbow|trans|transgender
1f3f3 fe0f 200d 26a7 fe0f	transgender flag	blue|flag|light|pink|transgender|white
1f3f4 200d 2620 fe0f	pirate flag	flag|jolly|pirate|plunder|roger|treasure
1f1e6 1f1e8	flag: Ascension Island	AC|flag
1f1e6 1f1e9	flag: Andorra	AD|flag
1f1e6 1f1ea	flag: United Arab Emirates	AE|flag
1f1e6 1f1eb	flag: Afghanistan	AF|flag
1f1e6 1f1ec	flag: Antigua & Barbuda	AG|flag
1f1e6 1f1ee	flag: Anguilla	AI|flag
1f1e6 1f1f1	flag: Albania	AL|flag
1f1e6 1f1f2	flag: Armenia	AM|flag
1f1e6 1f1f4	flag: Angola	AO|flag
1f1e6 1f1f6	flag: Antarctica	AQ|flag
1f1e6 1f1f7	flag: Argentina	AR|flag
1f1e6 1f1f8	flag: American Samoa	AS|flag
1f1e6 1f1f9	flag: Austria	AT|flag
1f1e6 1f1fa	flag: Australia	AU|flag
1f1e6 1f1fc	flag: Aruba	AW|flag
1f1e6 1f1fd	flag: Åland Islands	AX|flag
1f1e6 1f1ff	flag: Azerbaijan	AZ|flag
1f1e7 1f1e6	flag: Bosnia & Herzegovina	BA|flag
1f1e7 1f1e7	flag: Barbados	BB|flag
1f1e7 1f1e9	flag: Bangladesh	BD|flag
1f1e7 1f1ea	flag: Belgium	BE|flag
1f1e7 1f1eb	flag: Burkina Faso	BF|flag
1f1e7 1f1ec	flag: Bulgaria	BG|flag
1f1e7 1f1ed	flag: Bahrain	BH|flag
1f1e7 1f1ee	flag: Burundi	BI|flag
1f1e7 1f1ef	flag: Benin	BJ|flag
1f1e7 1f1f1	flag: St. Barthélemy	BL|flag
1f1e7 1f1f2	flag: Bermuda	BM|flag
1f1e7 1f1f3	flag: Brunei	BN|flag
1f1e7 1f1f4	flag: Bolivia	BO|flag
1f1e7 1f1f6	flag: Caribbean Netherlands	BQ|flag
1f1e7 1f1f7	flag: Brazil	BR|flag
1f1e7 1f1f8	flag: Bahamas	BS|flag
1f1e7 1f1f9	flag: Bhutan	BT|flag
1f1e7 1f1fb	flag: Bouvet Island	BV|flag
1f1e7 1f1fc	flag: Botswana	BW|flag
1f1e7 1f1fe	flag: Belarus	BY|flag
1f1e7 1f1ff	flag: Belize	BZ|flag
1f1e8 1f1e6	flag: Canada	CA|flag
1f1e8 1f1e8	flag: Cocos (Keeling) Islands	CC|flag
1f1e8 1f1e9	flag: Congo - Kinshasa	CD|flag
1f1e8 1f1eb	flag: Central African Republic	CF|flag
1f1e8 1f1ec	flag: Congo - Brazzaville	CG|flag
1f1e8 1f1ed	flag: Switzerland	CH|flag
1f1e8 1f1ee	flag: Côte d’Ivoire	CI|flag
1f1e8 1f1f0	flag: Cook Islands	CK|flag
1f1e8 1f1f1	flag: Chile	CL|flag
1f1e8 1f1f2	flag: Cameroon	CM|flag
1f1e8 1f1f3	flag: China	CN|flag
1f1e8 1f1f4	flag: Colombia	CO|flag
1f1e8 1f1f5	flag: Clipperton Island	CP|flag
1f1e8 1f1f6	flag: Sark	CQ|flag
1f1e8 1f1f7	flag: Costa Rica	CR|flag
1f1e8 1f1fa	flag: Cuba	CU|flag
1f1e8 1f1fb	flag: Cape Verde	CV|flag
1f1e8 1f1fc	flag: Curaçao	CW|flag
1f1e8 1f1fd	flag: Christmas Island	CX|flag
1f1e8 1f1fe	flag: Cyprus	CY|flag
1f1e8 1f1ff	flag: Czechia	CZ|flag
1f1e9 1f1ea	flag: Germany	DE|flag
1f1e9 1f1ec	flag: Diego Garcia	DG|flag
1f1e9 1f1ef	flag: Djibouti	DJ|flag
1f1e9 1f1f0	flag: Denmark	DK|flag
1f1e9 1f1f2	flag: Dominica	DM|flag
1f1e9 1f1f4	flag: Dominican Republic	DO|flag
1f1e9 1f1ff	flag: Algeria	DZ|flag
1f1ea 1f1e6	flag: Ceuta & Melilla	EA|flag
1f1ea 1f1e8	flag: Ecuador	EC|flag
1f1ea 1f1ea	flag: Estonia	EE|flag
1f1ea 1f1ec	flag: Egypt	EG|flag
1f1ea 1f1ed	flag: Western Sahara	EH|flag
1f1ea 1f1f7	flag: Eritrea	ER|flag
1f1ea 1f1f8	flag: Spain	ES|flag
1f1ea 1f1f9	flag: Ethiopia	ET|flag
1f1ea 1f1fa	flag: European Union	EU|flag
1f1eb 1f1ee	flag: Finland	FI|flag
1f1eb 1f1ef	flag: Fiji	FJ|flag
1f1eb 1f1f0	flag: Falkland Islands	FK|flag
1f1eb 1f1f2	flag: Micronesia	FM|flag
1f1eb 1f1f4	flag: Faroe Islands	FO|flag
1f1eb 1f1f7	flag: France	FR|flag
1f1ec 1f1e6	flag: Gabon	GA|flag
1f1ec 1f1e7	flag: United Kingdom	GB|flag
1f1ec 1f1e9	flag: Grenada	GD|flag
1f1ec 1f1ea	flag: Georgia	GE|flag
1f1ec 1f1eb	flag: French Guiana	GF|flag
1f1ec 1f1ec	flag: Guernsey	GG|flag
1f1ec 1f1ed	flag: Ghana	GH|flag
1f1ec 1f1ee	flag: Gibraltar	GI|flag
1f1ec 1f1f1	flag: Greenland	GL|flag
1f1ec 1f1f2	flag: Gambia	GM|flag
1f1ec 1f1f3	flag: Guinea	GN|flag
1f1ec 1f1f5	flag: Guadeloupe	GP|flag
1f1ec 1f1f6	flag: Equatorial Guinea	GQ|flag
1f1ec 1f1f7	flag: Greece	GR|flag
1f1ec 1f1f8	flag: South Georgia & South Sandwich Islands	GS|flag
1f1ec 1f1f9	flag: Guatemala	GT|flag
1f1ec 1f1fa	flag: Guam	GU|flag
1f1ec 1f1fc	flag: Guinea-Bissau	GW|flag
1f1ec 1f1fe	flag: Guyana	GY|flag
1f1ed 1f1f0	flag: Hong Kong SAR China	HK|flag
1f1ed 1f1f2	flag: Heard & McDonald Islands	HM|flag
1f1ed 1f1f3	flag: Honduras	HN|flag
1f1ed 1f1f7	flag: Croatia	HR|flag
1f1ed 1f1f9	flag: Haiti	HT|flag
1f1ed 1f1fa	flag: Hungary	HU|flag
1f1ee 1f1e8	flag: Canary Islands	IC|flag
1f1ee 1f1e9	flag: Indonesia	ID|flag
1f1ee 1f1ea	flag: Ireland	IE|flag
1f1ee 1f1f1	flag: Israel	IL|flag
1f1ee 1f1f2	flag: Isle of Man	IM|flag
1f1ee 1f1f3	flag: India	IN|flag
1f1ee 1f1f4	flag: British Indian Ocean Territory	IO|flag
1f1ee 1f1f6	flag: Iraq	IQ|flag
1f1ee 1f1f7	flag: Iran	IR|flag
1f1ee 1f1f8	flag: Iceland	IS|flag
1f1ee 1f1f9	flag: Italy	IT|flag
1f1ef 1f1ea	flag: Jersey	JE|flag
1f1ef 1f1f2	flag: Jamaica	JM|flag
1f1ef 1f1f4	flag: Jordan	JO|flag
1f1ef 1f1f5	flag: Japan	JP|flag
1f1f0 1f1ea	flag: Kenya	KE|flag
1f1f0 1f1ec	flag: Kyrgyzstan	KG|flag
1f1f0 1f1ed	flag: Cambodia	KH|flag
1f1f0 1f1ee	flag: Kiribati	KI|flag
1f1f0 1f1f2	flag: Comoros	KM|flag
1f1f0 1f1f3	flag: St. Kitts & Nevis	KN|flag
1f1f0 1f1f5	flag: North Korea	KP|flag
1f1f0 1f1f7	flag: South Korea	KR|flag
1f1f0 1f1fc	flag: Kuwait	KW|flag
1f1f0 1f1fe	flag: Cayman Islands	KY|flag
1f1f0 1f1ff	flag: Kazakhstan	KZ|flag
1f1f1 1f1e6	flag: Laos	LA|flag
1f1f1 1f1e7	flag: Lebanon	LB|flag
1f1f1 1f1e8	flag: St. Lucia	LC|flag
1f1f1 1f1ee	flag: Liechtenstein	LI|flag
1f1f1 1f1f0	flag: Sri Lanka	LK|flag
1f1f1 1f1f7	flag: Liberia	LR|flag
1f1f1 1f1f8	flag: Lesotho	LS|flag
1f1f1 1f1f9	flag: Lithuania	LT|flag
1f1f1 1f1fa	flag: Luxembourg	LU|flag
1f1f1 1f1fb	flag: Latvia	LV|flag
1f1f1 1f1fe	flag: Libya	LY|flag
1f1f2 1f1e6	flag: Morocco	MA|flag
1f1f2 1f1e8	flag: Monaco	MC|flag
1f1f2 1f1e9	flag: Moldova	MD|flag
1f1f2 1f1ea	flag: Montenegro	ME|flag
1f1f2 1f1eb	flag: St. Martin	MF|flag
1f1f2 1f1ec	flag: Madagascar	MG|flag
1f1f2 1f1ed	flag: Marshall Islands	MH|flag
1f1f2 1f1f0	flag: North Macedonia	MK|flag
1f1f2 1f1f1	flag: Mali	ML|flag
1f1f2 1f1f2	flag: Myanmar (Burma)	MM|flag
1f1f2 1f1f3	flag: Mongolia	MN|flag
1f1f2 1f1f4	flag: Macao SAR China	MO|flag
1f1f2 1f1f5	flag: Northern Mariana Islands	MP|flag
1f1f2 1f1f6	flag: Martinique	MQ|flag
1f1f2 1f1f7	flag: Mauritania	MR|flag
1f1f2 1f1f8	flag: Montserrat	MS|flag
1f1f2 1f1f9	flag: Malta	MT|flag
1f1f2 1f1fa	flag: Mauritius	MU|flag
1f1f2 1f1fb	flag: Maldives	MV|flag
1f1f2 1f1fc	flag: Malawi	MW|flag
1f1f2 1f1fd	flag: Mexico	MX|flag
1f1f2 1f1fe	flag: Malaysia	MY|flag
1f1f2 1f1ff	flag: Mozambique	MZ|flag
1f1f3 1f1e6	flag: Namibia	NA|flag
1f1f3 1f1e8	flag: New Caledonia	NC|flag
1f1f3 1f1ea	flag: Niger	NE|flag
1f1f3 1f1eb	flag: Norfolk Island	NF|flag
1f1f3 1f1ec	flag: Nigeria	NG|flag
1f1f3 1f1ee	flag: Nicaragua	NI|flag
1f1f3 1f1f1	flag: Netherlands	NL|flag
1f1f3 1f1f4	flag: Norway	NO|flag
1f1f3 1f1f5	flag: Nepal	NP|flag
1f1f3 1f1f7	flag: Nauru	NR|flag
1f1f3 1f1fa	flag: Niue	NU|flag
1f1f3 1f1ff	flag: New Zealand	NZ|flag
1f1f4 1f1f2	flag: Oman	OM|flag
1f1f5 1f1e6	flag: Panama	PA|flag
1f1f5 1f1ea	flag: Peru	PE|flag
1f1f5 1f1eb	flag: French Polynesia	PF|flag
1f1f5 1f1ec	flag: Papua New Guinea	PG|flag
1f1f5 1f1ed	flag: Philippines	PH|flag
1f1f5 1f1f0	flag: Pakistan	PK|flag
1f1f5 1f1f1	flag: Poland	PL|flag
1f1f5 1f1f2	flag: St. Pierre & Miquelon	PM|flag
1f1f5 1f1f3	flag: Pitcairn Islands	PN|flag
1f1f5 1f1f7	flag: Puerto Rico	PR|flag
1f1f5 1f1f8	flag: Palestinian Territories	PS|flag
1f1f5 1f1f9	flag: Portugal	PT|flag
1f1f5 1f1fc	flag: Palau	PW|flag
1f1f5 1f1fe	flag: Paraguay	PY|flag
1f1f6 1f1e6	flag: Qatar	QA|flag
1f1f7 1f1ea	flag: Réunion	RE|flag
1f1f7 1f1f4	flag: Romania	RO|flag
1f1f7 1f1f8	flag: Serbia	RS|flag
1f1f7 1f1fa	flag: Russia	RU|flag
1f1f7 1f1fc	flag: Rwanda	RW|flag
1f1f8 1f1e6	flag: Saudi Arabia	SA|flag
1f1f8 1f1e7	flag: Solomon Islands	SB|flag
1f1f8 1f1e8	flag: Seychelles	SC|flag
1f1f8 1f1e9	flag: Sudan	SD|flag
1f1f8 1f1ea	flag: Sweden	SE|flag
1f1f8 1f1ec	flag: Singapore	SG|flag
1f1f8 1f1ed	flag: St. Helena	SH|flag
1f1f8 1f1ee	flag: Slovenia	SI|flag
1f1f8 1f1ef	flag: Svalbard & Jan Mayen	SJ|flag
1f1f8 1f1f0	flag: Slovakia	SK|flag
1f1f8 1f1f1	flag: Sierra Leone	SL|flag
1f1f8 1f1f2	flag: San Marino	SM|flag
1f1f8 1f1f3	flag: Senegal	SN|flag
1f1f8 1f1f4	flag: Somalia	SO|flag
1f1f8 1f1f7	flag: Suriname	SR|flag
1f1f8 1f1f8	flag: South Sudan	SS|flag
1f1f8 1f1f9	flag: São Tomé & Príncipe	ST|flag
1f1f8 1f1fb	flag: El Salvador	SV|flag
1f1f8 1f1fd	flag: Sint Maarten	SX|flag
1f1f8 1f1fe	flag: Syria	SY|flag
1f1f8 1f1ff	flag: Eswatini	SZ|flag
1f1f9 1f1e6	flag: Tristan da Cunha	TA|flag
1f1f9 1f1e8	flag: Turks & Caicos Islands	TC|flag
1f1f9 1f1e9	flag: Chad	TD|flag
1f1f9 1f1eb	flag: French Southern Territories	TF|flag
1f1f9 1f1ec	flag: Togo	TG|flag
1f1f9 1f1ed	flag: Thailand	TH|flag
1f1f9 1f1ef	flag: Tajikistan	TJ|flag
1f1f9 1f1f0	flag: Tokelau	TK|flag
1f1f9 1f1f1	flag: Timor-Leste	TL|flag
1f1f9 1f1f2	flag: Turkmenistan	TM|flag
1f1f9 1f1f3	flag: Tunisia	TN|flag
1f1f9 1f1f4	flag: Tonga	TO|flag
1f1f9 1f1f7	flag: Türkiye	TR|flag
1f1f9 1f1f9	flag: Trinidad & Tobago	TT|flag
1f1f9 1f1fb	flag: Tuvalu	TV|flag
1f1f9 1f1fc	flag: Taiwan	TW|flag
1f1f9 1f1ff	flag: Tanzania	TZ|flag
1f1fa 1f1e6	flag: Ukraine	UA|flag
1f1fa 1f1ec	flag: Uganda	UG|flag
1f1fa 1f1f2	flag: U.S. Outlying Islands	UM|flag
1f1fa 1f1f3	flag: United Nations	UN|flag
1f1fa 1f1f8	flag: United States	US|flag
1f1fa 1f1fe	flag: Uruguay	UY|flag
1f1fa 1f1ff	flag: Uzbekistan	UZ|flag
1f1fb 1f1e6	flag: Vatican City	VA|flag
1f1fb 1f1e8	flag: St. Vincent & Grenadines	VC|flag
1f1fb 1f1ea	flag: Venezuela	VE|flag
1f1fb 1f1ec	flag: British Virgin Islands	VG|flag
1f1fb 1f1ee	flag: U.S. Virgin Islands	VI|flag
1f1fb 1f1f3	flag: Vietnam	VN|flag
1f1fb 1f1fa	flag: Vanuatu	VU|flag
1f1fc 1f1eb	flag: Wallis & Futuna	WF|flag
1f1fc 1f1f8	flag: Samoa	WS|flag
1f1fd 1f1f0	flag: Kosovo	XK|flag
1f1fe 1f1ea	flag: Yemen	YE|flag
1f1fe 1f1f9	flag: Mayotte	YT|flag
1f1ff 1f1e6	flag: South Africa	ZA|flag
1f1ff 1f1f2	flag: Zambia	ZM|flag
1f1ff 1f1fc	flag: Zimbabwe	ZW|flag
1f3f4 e0067 e0062 e0065 e006e e0067 e007f	flag: England	flag|gbeng
1f3f4 e0067 e0062 e0073 e0063 e0074 e007f	flag: Scotland	flag|gbsct
1f3f4 e0067 e0062 e0077 e006c e0073 e007f	flag: Wales	flag|gbwls
"#;
